package tools

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"encoding/json/jsontext"
	"fmt"
	"slices"
	"strings"
)

type inputKey struct {
	raw, sorted [sha256.Size]byte
}

// Sort a copy recursively without canonicalizing numbers through float64.
// Ambiguous objects with duplicate names retain their original member order.
func makeInputKey(raw json.RawMessage) inputKey {
	ordered := jsontext.Value(raw).Clone()
	if err := ordered.Format(jsontext.ReorderRawObjects(true)); err != nil {
		ordered, _ = json.Marshal(raw)
	}
	return inputKey{raw: sha256.Sum256(raw), sorted: sha256.Sum256(ordered)}
}

func (d *Declaration) UnmarshalJSON(data []byte) error {
	type wire Declaration
	if err := json.Unmarshal(data, (*wire)(d)); err != nil {
		return err
	}
	d.input = makeInputKey(d.Parameters)
	return nil
}

// PublicDeclaration normalizes JSON escaping and whitespace exactly as the
// provider wrapper does, preserving key order and numeric tokens.
func (b Binding) PublicDeclaration() Declaration {
	d := b.declaration
	d.Parameters, _ = json.Marshal(d.Parameters)
	d.input.raw = sha256.Sum256(d.Parameters)
	return d
}

func (b Binding) Matches(d Declaration) bool {
	// Callers can supply a literal or edit the public copy's Parameters.
	if b.entry.Namespace != DefaultNamespace && d.input.raw != sha256.Sum256(d.Parameters) {
		d.input = makeInputKey(d.Parameters)
	}
	return b.matchesCatalog(d)
}

// The registry and session owner publish immutable, precomputed declarations.
// Builtins always validate arguments with the current binary.
func (b Binding) matchesCatalog(d Declaration) bool {
	return b.entry.LLMName == d.Name && (b.entry.Namespace == DefaultNamespace || b.declaration.input.sorted == d.input.sorted)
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

// AvailableNames projects callable names without re-encoding schemas under the registry lock.
func (r *Registry) AvailableNames(refs []string, catalog map[string]Declaration) []string {
	names := make([]string, 0, len(refs))
	r.mu.Lock()
	for _, ref := range refs {
		if b, ok := r.resolve(ref); ok && b.matchesCatalog(catalog[ref]) {
			names = append(names, b.entry.LLMName)
		}
	}
	r.mu.Unlock()
	slices.Sort(names)
	return names
}
