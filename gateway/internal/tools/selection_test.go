package tools

import (
	"encoding/json"
	"slices"
	"testing"
)

func TestSelectionChecksPublicContract(t *testing.T) {
	spec := Spec{Name: "lookup", InputSchema: json.RawMessage(`{ "type": "object", "const":9007199254740993, "description":"<query>" }`)}
	b, err := newBinding("host", spec, nil)
	if err != nil {
		t.Fatal(err)
	}
	d := b.PublicDeclaration()
	d.Description = "display change"
	if !b.Matches(d) {
		t.Fatalf("same input rejected: %s", d.Parameters)
	}
	d.Name = "renamed"
	if b.Matches(d) {
		t.Fatal("new model name accepted")
	}
	d.Name = spec.Name
	d.Parameters = json.RawMessage(`{"type":"object","const":9007199254740992}`)
	if b.Matches(d) {
		t.Fatal("new contract accepted")
	}
	var kind string
	got, err := Unavailable(spec.Name, "offline").Execute(t.Context(), Invocation{OnToolError: func(k string) { kind = k }}, Call{Name: spec.Name})
	if err != nil || got.Success || got.Content != "offline" || kind != "error" {
		t.Fatalf("failed result: %+v %v %q", got, err, kind)
	}
}

func TestSelectionNamesAndAliases(t *testing.T) {
	r := NewRegistry()
	if err := InstallBuiltins(r); err != nil {
		t.Fatal(err)
	}
	for _, requested := range [][]string{{"Read", "default.Read", "Bash"}, {"default.Read", "Read", "default.Bash"}} {
		refs, err := NormalizeRefs(requested)
		if err != nil || !slices.Equal(refs, []string{"Read", "Bash"}) {
			t.Fatalf("refs: %v %v", refs, err)
		}
		bindings, _ := r.ResolveRefs(refs)
		snapshot, err := Bind(bindings)
		if err != nil || !slices.Equal(snapshot.Names(), []string{"Bash", "Read"}) {
			t.Fatal(snapshot.Names(), err)
		}
		catalog := map[string]Declaration{"Read": {Name: "Read"}, "Bash": {Name: "renamed"}}
		if got := r.AvailableNames(append(refs, "offline.lookup"), catalog); !slices.Equal(got, []string{"Read"}) {
			t.Fatal(got)
		}
	}
	if _, err := NormalizeRefs([]string{"Read", "Read"}); err == nil {
		t.Fatal("duplicate accepted")
	}
}
