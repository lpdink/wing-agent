package tools

import (
	"encoding/json"
	"slices"
	"strings"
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
	var changed Declaration
	if err := json.Unmarshal([]byte(`{"name":"lookup","parameters":{"type":"object","const":9007199254740992}}`), &changed); err != nil {
		t.Fatal(err)
	}
	if b.Matches(changed) {
		t.Fatal("new contract accepted")
	}
	unprepared := Declaration{Name: spec.Name, Parameters: spec.InputSchema}
	if b.Matches(unprepared) || (Binding{entry: b.entry}).Matches(unprepared) {
		t.Fatal("remote input without a prepared key matched")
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

func TestSelectionInputKeyPreservesPublishedJSON(t *testing.T) {
	const schema = `{"type":"object","anyOf":[{"z":9007199254740993,"a":1.234567890123456789},{"value":"<text>"}]}`
	const reordered = `{ "anyOf": [ {"a":1.234567890123456789, "z":9007199254740993}, {"value":"\u003ctext\u003e"} ], "type":"object" }`
	binding := func(raw string) Binding {
		t.Helper()
		b, err := newBinding("host", Spec{Name: "Find", InputSchema: json.RawMessage(raw)}, nil)
		if err != nil {
			t.Fatal(err)
		}
		return b
	}
	old := binding(schema)
	data, err := json.Marshal(old.PublicDeclaration())
	const want = `{"name":"Find","description":"","parameters":{"type":"object","anyOf":[{"z":9007199254740993,"a":1.234567890123456789},{"value":"\u003ctext\u003e"}]}}`
	if err != nil || string(data) != want || string(old.declaration.Parameters) != schema {
		t.Fatalf("published schema changed: %s, %v", data, err)
	}
	var cold Declaration
	if err := json.Unmarshal(data, &cold); err != nil {
		t.Fatal(err)
	}
	if again, err := json.Marshal(cold); err != nil || string(again) != want {
		t.Fatalf("snapshot roundtrip: %s, %v", again, err)
	}
	for _, tc := range []struct {
		raw   string
		match bool
	}{
		{reordered, true},
		{strings.Replace(schema, "993", "992", 1), false},
		{strings.Replace(schema, "789", "788", 1), false},
		{strings.Replace(schema, `"z":9007199254740993`, `"z":"9007199254740993"`, 1), false},
		{strings.Replace(schema, `"value"`, `"renamed"`, 1), false},
		{`{"type":"object","anyOf":[{"value":"<text>"},{"z":9007199254740993,"a":1.234567890123456789}]}`, false},
	} {
		current := binding(tc.raw)
		for _, expected := range []Declaration{old.PublicDeclaration(), cold} {
			if current.Matches(expected) != tc.match {
				t.Fatalf("unexpected match for %s, expected %t", tc.raw, tc.match)
			}
		}
	}
	if err := json.Unmarshal([]byte(`{"parameters":{},"name":12}`), &cold); err == nil {
		t.Fatal("invalid declaration accepted")
	}
	duplicate := binding(`{"type":"object", "x":1, "x":2}`)
	if !duplicate.Matches(duplicate.PublicDeclaration()) || binding(`{"type":"object","x":2}`).Matches(duplicate.PublicDeclaration()) {
		t.Fatal("duplicate members lost their original contract")
	}
}
