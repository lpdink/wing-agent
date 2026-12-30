package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strings"
)

// PublicDeclaration normalizes JSON escaping and whitespace exactly as the
// provider wrapper does, preserving key order and numeric tokens.
func (b Binding) PublicDeclaration() Declaration {
	d := b.declaration
	d.Parameters, _ = json.Marshal(d.Parameters)
	return d
}

func (b Binding) Matches(d Declaration) bool {
	return b.entry.LLMName == d.Name && (bytes.Equal(b.declaration.Parameters, d.Parameters) || bytes.Equal(b.PublicDeclaration().Parameters, d.Parameters))
}

// Unavailable returns a normal failed tool result through the same validation,
// accounting and pairing path as a host-reported error.
func Unavailable(name, reason string) Snapshot {
	handler := func(context.Context, Invocation, json.RawMessage) (Output, error) {
		return Output{}, ToolError(reason)
	}
	s, _ := Bind([]Binding{{entry: Entry{LLMName: name}, handler: handler}})
	return s
}

func CanonicalRef(ref string) string {
	if name, ok := strings.CutPrefix(ref, DefaultNamespace+"."); ok && !strings.Contains(name, ".") {
		return name
	}
	return ref
}

// NormalizeRefs coalesces alternate spellings of the same builtin. Explicit
// duplicates of a single spelling still fail validation.
func NormalizeRefs(requested []string) ([]string, error) {
	refs := make([]string, 0, len(requested))
	seen := make(map[string]string, len(requested))
	for _, raw := range requested {
		ref := CanonicalRef(raw)
		if first, ok := seen[ref]; ok {
			if first != raw {
				continue
			}
			return nil, fmt.Errorf("LLM name collision: '%s' is claimed by both %s and %s", ref, ref, ref)
		}
		seen[ref] = raw
		refs = append(refs, ref)
	}
	return refs, nil
}

func (s Snapshot) Names() []string {
	names := make([]string, 0, len(s.byName))
	for name := range s.byName {
		names = append(names, name)
	}
	slices.Sort(names)
	return names
}

// AvailableNames projects the selected model names without retaining handlers
// or copying the parameter schemas. Input checks belong to call admission.
func (r *Registry) AvailableNames(refs []string, catalog map[string]Declaration) []string {
	names := make([]string, 0, len(refs))
	r.mu.Lock()
	for _, ref := range refs {
		if b, ok := r.resolve(ref); ok && catalog[ref].Name == b.entry.LLMName {
			names = append(names, b.entry.LLMName)
		}
	}
	r.mu.Unlock()
	slices.Sort(names)
	return names
}
