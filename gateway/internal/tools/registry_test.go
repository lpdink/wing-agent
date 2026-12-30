package tools

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"
)

func TestInputSchemaValidationAndDeclaration(t *testing.T) {
	raw := json.RawMessage(`{"type":"object","properties":{"value":{"const":9007199254740993},"nested":{"type":"array","items":{"type":"object"}}},"required":["value"],"additionalProperties":false}`)
	if err := ValidateInputSchema(raw); err != nil {
		t.Fatalf("valid input_schema rejected: %v", err)
	}
	spec := Spec{Name: "Echo", Description: "schema", InputSchema: raw}
	declaration, err := spec.declaration()
	if err != nil {
		t.Fatalf("declaration: %v", err)
	}
	if declaration.Name != "Echo" || declaration.Description != "schema" || !bytes.Equal(declaration.Parameters, raw) {
		t.Fatalf("input_schema declaration lost data: %+v", declaration)
	}
	for _, invalid := range []json.RawMessage{
		nil,
		json.RawMessage(`  `),
		json.RawMessage(`{`),
		json.RawMessage(`[]`),
		json.RawMessage(`{}`),
		json.RawMessage(`{"type":"array"}`),
		json.RawMessage(`{"type":1}`),
	} {
		if err := ValidateInputSchema(invalid); err == nil {
			t.Fatalf("invalid input_schema accepted: %s", invalid)
		}
	}
	conflict := Spec{Name: "Echo", InputSchema: raw, Params: []Param{{Name: "x", Type: "string"}}}
	if _, err := conflict.declaration(); err == nil || !strings.Contains(err.Error(), "either params or input_schema") {
		t.Fatalf("params + input_schema = %v", err)
	}
	invalid := Spec{Name: "Echo", InputSchema: json.RawMessage(`{}`)}
	if _, err := invalid.declaration(); err == nil || !strings.Contains(err.Error(), "type object") {
		t.Fatalf("invalid input_schema declaration = %v", err)
	}
}
