package tools

import (
	"bytes"
	"cmp"
	"encoding/json"
	"fmt"
	"maps"
	"slices"
	"strings"
	"sync"
)

// Param and Spec describe tools independently of their executable handlers.
type Param struct {
	Name        string          `json:"name"`
	Type        string          `json:"type"`
	Description string          `json:"description,omitempty"`
	Default     json.RawMessage `json:"default,omitempty"`
	Required    *bool           `json:"required,omitempty"`
	Enum        []string        `json:"enum,omitempty"`
	Items       json.RawMessage `json:"items,omitempty"`
}

type Spec struct {
	Name        string  `json:"name"`
	LLMName     *string `json:"llm_name,omitempty"`
	Description string  `json:"description"`
	Params      []Param `json:"params"`
	StrictArgs  bool    `json:"-"`
}

// Declaration contains only the schema needed by model and context adapters.
// Parameters encodes properties in registration order.
type Declaration struct {
	Name        string          `json:"name"`
	Description string          `json:"description"`
	Parameters  json.RawMessage `json:"parameters"`
}

func (s Spec) EffectiveName() string {
	if s.LLMName != nil {
		return *s.LLMName
	}
	return s.Name
}

func (s Spec) declaration() (Declaration, error) {
	types := []string{"string", "integer", "number", "boolean", "array", "object"}
	type property struct {
		Type        string          `json:"type"`
		Description string          `json:"description,omitempty"`
		Enum        []string        `json:"enum,omitempty"`
		Default     json.RawMessage `json:"default,omitempty"`
		Items       json.RawMessage `json:"items,omitempty"`
	}
	properties := make(map[string][]byte, len(s.Params))
	order := make([]string, 0, len(s.Params))
	required := make([]string, 0, len(s.Params))
	for _, p := range s.Params {
		if !slices.Contains(types, p.Type) {
			return Declaration{}, fmt.Errorf("invalid parameter type %q", p.Type)
		}
		value := property{Type: p.Type, Description: p.Description, Enum: p.Enum, Default: p.Default}
		isRequired := len(p.Default) == 0 || bytes.Equal(bytes.TrimSpace(p.Default), []byte("null"))
		if isRequired {
			value.Default = nil
		}
		if p.Required != nil {
			isRequired = *p.Required
		}
		if isRequired {
			required = append(required, p.Name)
		}
		items := bytes.TrimSpace(p.Items)
		if len(items) != 0 && !bytes.Equal(items, []byte("null")) {
			if items[0] == '"' {
				var itemType string
				if json.Unmarshal(items, &itemType) != nil || !slices.Contains(types, itemType) {
					return Declaration{}, fmt.Errorf("invalid array item type for %q", p.Name)
				}
				items = append(append([]byte(`{"type":`), items...), '}')
			} else {
				var itemObject map[string]json.RawMessage
				if json.Unmarshal(items, &itemObject) != nil || itemObject == nil {
					return Declaration{}, fmt.Errorf("invalid array items for %q", p.Name)
				}
				if len(itemObject) == 0 {
					items = nil
				}
			}
			if p.Type == "array" {
				value.Items = items
			}
		}
		encoded, err := json.Marshal(value)
		if err != nil {
			return Declaration{}, fmt.Errorf("parameter %q: %w", p.Name, err)
		}
		if _, ok := properties[p.Name]; !ok {
			order = append(order, p.Name)
		}
		properties[p.Name] = encoded
	}
	var schema bytes.Buffer
	schema.WriteString(`{"type":"object","properties":{`)
	for i, name := range order {
		if i > 0 {
			schema.WriteByte(',')
		}
		key, _ := json.Marshal(name)
		schema.Write(key)
		schema.WriteByte(':')
		schema.Write(properties[name])
	}
	schema.WriteString(`},"required":`)
	encoded, _ := json.Marshal(required)
	schema.Write(encoded)
	if s.StrictArgs {
		schema.WriteString(`,"additionalProperties":false`)
	}
	schema.WriteByte('}')
	return Declaration{Name: s.EffectiveName(), Description: s.Description, Parameters: schema.Bytes()}, nil
}

// Entry is the public tool catalog projection.
type Entry struct {
	Ref         string `json:"ref"`
	Namespace   string `json:"namespace"`
	Name        string `json:"name"`
	LLMName     string `json:"llm_name"`
	Description string `json:"description"`
}

type Binding struct {
	entry       Entry
	declaration Declaration
	handler     Handler
	strictArgs  []string
}

func (b Binding) Entry() Entry { return b.entry }

func newBinding(namespace string, spec Spec, handler Handler) (Binding, error) {
	decl, err := spec.declaration()
	if err != nil {
		return Binding{}, err
	}
	ref := spec.Name
	if namespace != DefaultNamespace {
		ref = namespace + "." + spec.Name
	}
	var strictArgs []string
	if spec.StrictArgs {
		strictArgs = make([]string, 0, len(spec.Params))
		for _, param := range spec.Params {
			strictArgs = append(strictArgs, param.Name)
		}
	}
	return Binding{Entry{ref, namespace, spec.Name, decl.Name, decl.Description}, decl, handler, strictArgs}, nil
}

// Snapshot preserves binding order and remains usable after catalog changes.
type Snapshot struct {
	ordered []Binding
	byName  map[string]Binding
}

func Bind(bindings []Binding) (Snapshot, error) {
	s := Snapshot{ordered: slices.Clone(bindings), byName: make(map[string]Binding, len(bindings))}
	for _, binding := range bindings {
		name := binding.entry.LLMName
		if b, ok := s.byName[name]; ok {
			return Snapshot{}, fmt.Errorf("LLM name collision: '%s' is claimed by both %s and %s", name, b.entry.Ref, binding.entry.Ref)
		}
		s.byName[name] = binding
	}
	return s, nil
}

func (s Snapshot) Declarations() []Declaration {
	out := make([]Declaration, 0, len(s.ordered))
	for _, binding := range s.ordered {
		d := binding.declaration
		d.Parameters = bytes.Clone(d.Parameters)
		out = append(out, d)
	}
	slices.SortFunc(out, func(a, b Declaration) int { return cmp.Compare(a.Name, b.Name) })
	return out
}

func (s Snapshot) Refs() []string {
	refs := make([]string, 0, len(s.ordered))
	for _, b := range s.ordered {
		refs = append(refs, b.entry.Ref)
	}
	return refs
}

// RefsByLLMName returns the stored references ordered by effective model name.
func (s Snapshot) RefsByLLMName() []string {
	names := slices.Sorted(maps.Keys(s.byName))
	refs := make([]string, 0, len(names))
	for _, name := range names {
		refs = append(refs, s.byName[name].entry.Ref)
	}
	return refs
}

// Registry owns the catalog. Remote uses the same mutex to couple connection
// identity and catalog mutation without exposing partial registration.
type Registry struct {
	mu         sync.Mutex
	namespaces map[string]map[string]Binding
	builtins   *builtinState
}

func NewRegistry() *Registry { return &Registry{namespaces: make(map[string]map[string]Binding)} }

// ForgetSession releases TodoWrite state after permanent session removal.
// Call after the session's tool workers stop. An eviction of a resumable
// session keeps its list for the remainder of this gateway process.
func (r *Registry) ForgetSession(sessionID string) {
	r.mu.Lock()
	state := r.builtins
	r.mu.Unlock()
	if state == nil {
		return
	}
	state.todoMu.Lock()
	defer state.todoMu.Unlock()
	delete(state.todos, sessionID)
}

func (r *Registry) List() []Entry {
	r.mu.Lock()
	defer r.mu.Unlock()
	out := make([]Entry, 0)
	for _, bindings := range r.namespaces {
		for _, b := range bindings {
			out = append(out, b.entry)
		}
	}
	slices.SortFunc(out, func(a, b Entry) int {
		return cmp.Or(cmp.Compare(a.Namespace, b.Namespace), cmp.Compare(a.Name, b.Name))
	})
	return out
}

func (r *Registry) Resolve(ref string) (Binding, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.resolve(ref)
}

// ResolveRefs resolves a list against one catalog state. Unresolved entries
// are returned in input order so the caller can apply its restore or API policy.
func (r *Registry) ResolveRefs(refs []string) (bindings []Binding, missing []string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	for _, ref := range refs {
		if b, ok := r.resolve(ref); ok {
			bindings = append(bindings, b)
		} else {
			missing = append(missing, ref)
		}
	}
	return bindings, missing
}

func (r *Registry) resolve(ref string) (Binding, bool) {
	namespace, name := DefaultNamespace, ref
	if i := strings.LastIndexByte(ref, '.'); i >= 0 {
		namespace, name = ref[:i], ref[i+1:]
	}
	if namespace == "" || name == "" {
		return Binding{}, false
	}
	b, ok := r.namespaces[namespace][name]
	return b, ok
}

func (r *Registry) registerLocked(namespace string, bindings []Binding) error {
	current := r.namespaces[namespace]
	for _, b := range bindings {
		if _, ok := current[b.entry.Name]; ok {
			//lint:ignore ST1005 Preserve the remote tool registration error asserted by SDK probes.
			return fmt.Errorf("Tool '%s' already registered in namespace '%s'", b.entry.Name, namespace)
		}
	}
	if current == nil {
		current = make(map[string]Binding, len(bindings))
		r.namespaces[namespace] = current
	}
	for _, b := range bindings {
		current[b.entry.Name] = b
	}
	return nil
}
