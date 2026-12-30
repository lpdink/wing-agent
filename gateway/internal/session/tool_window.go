package session

import (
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

func canonicalRef(ref string) string {
	if name, ok := strings.CutPrefix(ref, tools.DefaultNamespace+"."); ok && !strings.Contains(name, ".") {
		return name
	}
	return ref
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
	refs := make([]string, 0, len(requested))
	seen := make(map[string]string, len(requested))
	for _, raw := range requested {
		ref := canonicalRef(raw)
		if first, ok := seen[ref]; ok {
			if first != raw {
				continue
			}
			return toolWindow{}, invalidf("LLM name collision: '%s' is claimed by both %s and %s", ref, ref, ref)
		}
		seen[ref] = raw
		refs = append(refs, ref)
	}
	catalog := maps.Clone(w.Catalog)
	if !hot {
		maps.DeleteFunc(catalog, func(ref string, _ tools.Declaration) bool { _, keep := seen[ref]; return !keep })
	}
	if catalog == nil {
		catalog = make(map[string]tools.Declaration)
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
		b.restoreConflict = true
		window = toolWindow{Selected: slices.Clone(requested), Catalog: map[string]tools.Declaration{}}
	}
	b.window = window
	b.resetDeclarations()
	return nil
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
	w.Published = w.Selected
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
	b.window = w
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
	if b.restoreConflict {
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

func (b binding) availableTools(registry *tools.Registry) tools.Snapshot {
	live, _ := registry.ResolveRefs(b.window.Selected)
	live = slices.DeleteFunc(live, func(entry tools.Binding) bool {
		e := entry.Entry()
		return b.window.Catalog[e.Ref].Name != e.LLMName
	})
	snapshot, _ := tools.Bind(live)
	return snapshot
}

// ResolveTool admits one call against the latest committed selection. The
// registry owns dispatch and settlement after admission.
func (t *Turn) ResolveTool(ctx context.Context, name string, fallback tools.Snapshot) (tools.Snapshot, error) {
	if t.session.managed == nil {
		return fallback, nil
	}
	return invoke(ctx, t.session, func(st *state) (tools.Snapshot, error) {
		if st.active != t {
			return tools.Snapshot{}, ErrStaleTurn
		}
		m := st.managed
		if m.binding.pendingPublication != nil {
			return tools.Snapshot{}, errors.Join(ErrUncertainHistory, storage.ErrBindingUnconfirmed)
		}
		w := m.binding.window
		ref := w.owner(name)
		if ref == "" {
			return tools.Snapshot{}, nil
		}
		if !slices.Contains(w.Selected, ref) {
			return tools.Unavailable(name, "Tool is not selected: "+ref), nil
		}
		entry, ok := m.service.options.Tools.Resolve(ref)
		if !ok {
			return tools.Unavailable(name, "Tool host is not available: "+toolNamespace(ref)), nil
		}
		if !entry.Matches(w.Catalog[ref]) {
			return tools.Unavailable(name, "Tool contract has changed: "+ref), nil
		}
		return tools.Bind([]tools.Binding{entry})
	})
}
