package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"slices"
)

type promptHost struct {
	host      *Host
	requestID string
	cancel    func(string)
}

// ScopedTools binds a prompt to this attachment without publishing any refs.
func (r *Remote) ScopedTools(host *Host, requestID string, specs []Declaration, cancel func(string)) ([]Binding, error) {
	if host == nil || host.ctx.Err() != nil || requestID == "" || cancel == nil {
		return nil, errors.New("scoped_tools requires an active WebSocket host and request_id")
	}
	scope := &promptHost{host, requestID, cancel}
	bindings := make([]Binding, 0, len(specs))
	for _, spec := range specs {
		if !llmNamePattern.MatchString(spec.Name) {
			return nil, errors.New("scoped_tools name must match ^[A-Za-z0-9_-]{1,64}$")
		}
		if _, exists := r.registry.Resolve(spec.Name); exists {
			return nil, errors.New("scoped_tools cannot replace built-in tools")
		}
		var schema map[string]json.RawMessage
		var kind string
		if json.Unmarshal(spec.Parameters, &schema) != nil || json.Unmarshal(schema["type"], &kind) != nil || kind != "object" {
			return nil, errors.New("scoped_tools input_schema must declare type object")
		}
		spec.Parameters = bytes.Clone(spec.Parameters)
		bindings = append(bindings, Binding{
			entry: Entry{Name: spec.Name, LLMName: spec.Name, Description: spec.Description}, declaration: spec,
			handler: func(ctx context.Context, inv Invocation, args json.RawMessage) (Output, error) {
				return r.dispatchWithScope(ctx, &inv, host.clientID, spec.Name, args, scope)
			},
		})
	}
	return bindings, nil
}

// Templates that restrict the standard built-ins cannot gain new capabilities.
func (r *Registry) AllowsScopedTools(base Snapshot) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.builtins == nil {
		return false
	}
	for _, name := range r.builtins.names {
		if base.byName[name].entry.Namespace != DefaultNamespace {
			return false
		}
	}
	return true
}

func (s Snapshot) WithScopedTools(extra Snapshot) (Snapshot, error) {
	if len(extra.ordered) == 0 {
		return s, nil
	}
	combined, err := Bind(slices.Concat(s.ordered, extra.ordered))
	if err != nil {
		return Snapshot{}, err
	}
	combined.scoped = true
	return combined, nil
}

func (s Snapshot) HasScopedTools() bool { return s.scoped }
