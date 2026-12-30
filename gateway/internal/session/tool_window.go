package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// The catalog also reserves names already published by a reminder, even if
// subsequently removed. The owner replaces the map rather than mutating it.
type toolWindow struct {
	Selected  []string                     `json:"selected"`
	Published []string                     `json:"published"`
	Catalog   map[string]tools.Declaration `json:"catalog"`
	Root      string                       `json:"root,omitempty"`
}

func toolNamespace(ref string) string {
	if namespace, _, ok := strings.Cut(ref, "."); ok {
		return namespace
	}
	return tools.DefaultNamespace
}

func (w toolWindow) project(refs []string) []conversation.ToolDeclaration {
	out := make([]conversation.ToolDeclaration, 0, len(refs))
	for _, ref := range refs {
		d, ok := w.Catalog[ref]
		if !ok {
			continue
		}
		schema, _ := json.Marshal(struct {
			Type     string            `json:"type"`
			Function tools.Declaration `json:"function"`
		}{"function", d})
		out = append(out, conversation.ToolDeclaration{Namespace: toolNamespace(ref), Name: d.Name, OpenAI: schema})
	}
	return out
}

func (w toolWindow) declarations() conversation.Declarations {
	published := w.project(w.Published)
	if slices.Equal(w.Published, w.Selected) {
		return conversation.SyncDeclarations(published)
	}
	return conversation.RestoreDeclarations(published, w.project(w.Selected))
}

func (w toolWindow) owner(name string) string {
	for ref, d := range w.Catalog {
		if d.Name == name {
			return ref
		}
	}
	return ""
}

func (w toolWindow) withSelection(registry *tools.Registry, requested []string, allowMissing, hot bool) (toolWindow, error) {
	refs, err := tools.NormalizeRefs(requested)
	if err != nil {
		return toolWindow{}, invalidf("%s", err)
	}
	catalog := make(map[string]tools.Declaration, len(refs))
	if hot {
		maps.Copy(catalog, w.Catalog)
	} else {
		for _, ref := range refs {
			if d, ok := w.Catalog[ref]; ok {
				catalog[ref] = d
			}
		}
	}
	next := toolWindow{Selected: refs, Published: w.Published, Catalog: catalog, Root: w.Root}
	var needed []string
	for _, ref := range refs {
		if _, ok := catalog[ref]; !ok && !slices.Contains(w.Selected, ref) {
			needed = append(needed, ref)
		}
	}
	if len(needed) == 0 {
		return next, nil
	}
	entries, missing := registry.ResolveRefs(needed)
	if len(missing) > 0 && !allowMissing {
		return toolWindow{}, invalidf("cannot resolve tool reference: '%s'", missing[0])
	}
	owners := make(map[string]string, len(catalog)+len(entries))
	for ref, decl := range catalog {
		owners[decl.Name] = ref
	}
	for _, entry := range entries {
		e := entry.Entry()
		if other := owners[e.LLMName]; other != "" {
			return toolWindow{}, invalidf("LLM name collision: '%s' is claimed by both %s and %s", e.LLMName, other, e.Ref)
		}
		owners[e.LLMName] = e.Ref
		catalog[e.Ref] = entry.PublicDeclaration()
	}
	return next, nil
}

func (b *binding) bindTools(registry *tools.Registry, refs *[]string, restore bool) error {
	requested := b.template.Tools
	if refs != nil {
		requested = *refs
	}
	window, err := (toolWindow{}).withSelection(registry, requested, restore || refs == nil, false)
	if err != nil {
		if !restore || refs == nil {
			return err
		}
		// Recorded collisions grant nothing until the selection is repaired.
		b.restoreConflict = err.Error()
		window = toolWindow{Selected: slices.Clone(requested), Catalog: map[string]tools.Declaration{}}
	}
	b.window = window
	b.resetDeclarations()
	return nil
}

func (w toolWindow) knownRefs(refs []string) []string {
	published := make([]string, 0, len(refs))
	for _, ref := range refs {
		if _, ok := w.Catalog[ref]; ok {
			published = append(published, ref)
		}
	}
	return published
}

// Only a fresh window adopts the current binary's builtin schemas. Keep the
// previous catalog immutable for in-flight requests and failed commits.
func (w *toolWindow) refreshBuiltins(registry *tools.Registry) bool {
	changed := false
	for _, ref := range w.Selected {
		old, known := w.Catalog[ref]
		if !known || toolNamespace(ref) != tools.DefaultNamespace {
			continue
		}
		entry, ok := registry.Resolve(ref)
		if !ok || entry.Entry().LLMName != old.Name {
			continue
		}
		current := entry.PublicDeclaration()
		if current.Description == old.Description && bytes.Equal(current.Parameters, old.Parameters) {
			continue
		}
		if !changed {
			w.Catalog = maps.Clone(w.Catalog)
			changed = true
		}
		w.Catalog[ref] = current
	}
	return changed
}

func (b *binding) resetDeclarations() {
	w := &b.window
	catalog := make(map[string]tools.Declaration, len(w.Selected))
	for _, ref := range w.Selected {
		if d, ok := w.Catalog[ref]; ok {
			catalog[ref] = d
		}
	}
	w.Catalog = catalog
	w.Published = w.knownRefs(w.Selected)
	b.declarations = conversation.SyncDeclarations(w.project(w.Selected))
}

func (b *binding) stageTools(log storage.MessageLog, meta *storage.Metadata) (json.RawMessage, error) {
	meta.Tools = ptr(slices.Clone(b.window.Selected))
	if log != nil && meta.ToolSnapshot != "" {
		if _, err := meta.ReadTools(log); err != nil {
			return nil, err
		}
	}
	data, err := json.Marshal(b.window)
	if err != nil {
		return nil, err
	}
	return data, meta.StageTools(log, data)
}

func (b *binding) restoreTools(log storage.MessageLog, meta storage.Metadata, chain *conversation.Chain) error {
	if meta.ToolSnapshot == "" {
		b.window.Root = chain.ToolWindowRoot()
		return nil
	}
	data, err := meta.ReadTools(log)
	if err != nil {
		return err
	}
	var w toolWindow
	if err := json.Unmarshal(data, &w); err != nil || w.Catalog == nil || !slices.Equal(w.Selected, value(meta.Tools)) {
		return fmt.Errorf("%w: tool selection mismatch", storage.ErrMetadataUnavailable)
	}
	w.Published = w.knownRefs(w.Published)
	b.window = w
	// A later binary must replay the catalog in effect at the last compact.
	// Changed builtin schemas are committed atomically with that history.
	if root := chain.ToolWindowRoot(); w.Root != root {
		b.window.Root = root
		b.resetDeclarations()
	} else {
		b.declarations = w.declarations()
	}
	return nil
}

// Ref-only records can acquire a baseline once the exact source is online.
// Existing declarations never follow catalog churn.
func (st *state) refreshTools() error {
	m := st.managed
	b := &m.binding
	if b.pendingPublication != nil {
		return errors.Join(ErrUncertainHistory, storage.ErrBindingUnconfirmed)
	}
	if b.restoreConflict != "" {
		return nil
	}
	var missing []string
	save := false
	for _, ref := range b.window.Selected {
		if _, ok := b.window.Catalog[ref]; !ok {
			missing = append(missing, ref)
		} else if m.metadata.ToolSnapshot == "" && toolNamespace(ref) != tools.DefaultNamespace {
			save = true
		}
	}
	// A resolved ref-only session also needs to pin its first builtin prefix
	// before a later binary can pick it up.
	if m.metadata.ToolSnapshot == "" && len(missing) == 0 && len(b.window.Selected) > 0 {
		save = true
	}
	next := *b
	if len(missing) > 0 {
		resolved, _ := m.service.options.Tools.ResolveRefs(missing)
		if len(resolved) == 0 && !save {
			return nil
		}
		next.window.Catalog = maps.Clone(b.window.Catalog)
		for _, entry := range resolved {
			e := entry.Entry()
			if next.window.owner(e.LLMName) != "" {
				continue
			}
			next.window.Catalog[e.Ref] = entry.PublicDeclaration()
			save = true
		}
		if save {
			// Learning a selected tool's schema does not publish it into an active prefix.
			if m.metadata.ToolSnapshot == "" || !conversation.HasToolContext(st.chain.Window()) {
				next.window.Published = next.window.knownRefs(next.window.Selected)
			}
			next.declarations = next.window.declarations()
		}
	}
	if !save {
		return nil
	}
	meta := m.metadata
	if _, err := next.stageTools(m.log, &meta); err != nil {
		return err
	}
	if err := st.saveMetadata(meta); err != nil {
		return err
	}
	*b = next
	return nil
}

// ToolAdmission captures the handler and its permission mode together. An
// unmanaged turn uses the caller's binding for both.
type ToolAdmission struct {
	Tools tools.Snapshot
	Yolo  bool
}

func (t *Turn) ResolveTool(ctx context.Context, name string, fallback ToolAdmission) (ToolAdmission, error) {
	if t.session.managed == nil {
		return fallback, nil
	}
	return invoke(ctx, t.session, func(st *state) (ToolAdmission, error) {
		if st.active != t {
			return ToolAdmission{}, ErrStaleTurn
		}
		m := st.managed
		if m.binding.pendingPublication != nil {
			return ToolAdmission{}, errors.Join(ErrUncertainHistory, storage.ErrBindingUnconfirmed)
		}
		if conflict := m.binding.restoreConflict; conflict != "" {
			return ToolAdmission{Tools: tools.Unavailable(name, conflict)}, nil
		}
		snapshot, err := m.binding.window.resolve(m.service.options.Tools, name)
		return ToolAdmission{Tools: snapshot, Yolo: m.binding.yolo}, err
	})
}

func (w toolWindow) resolve(registry *tools.Registry, name string) (tools.Snapshot, error) {
	ref := w.owner(name)
	if ref == "" {
		return tools.Snapshot{}, nil
	}
	if !slices.Contains(w.Selected, ref) {
		return tools.Unavailable(name, "Tool is not selected: "+ref), nil
	}
	entry, ok := registry.Resolve(ref)
	if !ok {
		return tools.Unavailable(name, "Tool host is not available: "+toolNamespace(ref)), nil
	}
	// Builtins validate arguments with the current binary. Only a remote route
	// can substitute a different input contract behind the selected reference.
	if entry.Entry().LLMName != name || (entry.Entry().Namespace != tools.DefaultNamespace && !entry.Matches(w.Catalog[ref])) {
		return tools.Unavailable(name, "Tool contract has changed: "+ref), nil
	}
	return tools.Bind([]tools.Binding{entry})
}
