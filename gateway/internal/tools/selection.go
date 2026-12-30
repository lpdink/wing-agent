package tools

import (
	"bytes"
	"context"
	"encoding/json"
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
