package tools

import (
	"bytes"
	"encoding/json"
	"flag"
	"os"
	"testing"
)

var updateDeclarations = flag.Bool("update-tool-declarations", false, "write the reviewed built-in tool declarations")

func TestBuiltinDeclarations(t *testing.T) {
	registry := NewRegistry()
	if err := InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	if err := InstallMemory(registry, nil); err != nil {
		t.Fatal(err)
	}
	var refs []string
	for _, entry := range registry.List() {
		refs = append(refs, entry.Ref)
	}
	bindings, missing := registry.ResolveRefs(refs)
	if len(missing) != 0 {
		t.Fatalf("missing tools: %v", missing)
	}
	if _, err := Bind(bindings); err != nil {
		t.Fatal(err)
	}
	var declarations []Declaration
	for _, binding := range bindings {
		declarations = append(declarations, binding.PublicDeclaration())
	}
	got, err := json.MarshalIndent(declarations, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	got = append(got, '\n')
	const path = "testdata/builtin-declarations.json"
	if *updateDeclarations {
		if err := os.WriteFile(path, got, 0644); err != nil {
			t.Fatal(err)
		}
		return
	}
	want, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(want, got) {
		t.Fatalf("model-visible tool declarations changed. Review names, prompts, parameter semantics and token cost. For intentional changes, run from gateway: go test ./internal/tools -run '^TestBuiltinDeclarations$' -update-tool-declarations and inspect the diff in %s", path)
	}
}
