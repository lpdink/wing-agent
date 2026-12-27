package yamlvalue

import (
	"reflect"
	"strings"
	"testing"
)

func TestDocumentMergePrecedenceAndSharedCollections(t *testing.T) {
	raw := []byte(`base: &base {options: &options [a, b], mode: inherited}
merged: {mode: override, <<: *base}
ordered: !!pairs [{option: *options}, {option: manual}]
`)
	value, err := ParseDocument(raw)
	if err != nil {
		t.Fatal(err)
	}
	root := value.(Mapping)
	options := Resolve(root[0].Value).(Mapping)[0].Value.(*Reference)
	merged := root[1].Value.(Mapping)
	if !reflect.DeepEqual(Resolve(options), []any{"a", "b"}) || merged[0].Value != options ||
		merged[1].Value != "override" {
		t.Fatalf("merged = %#v", merged)
	}
	pairs := root[2].Value.(PairSequence)
	if pairs.Tag != "!!pairs" || pairs.Items[0].([]any)[1] != options ||
		!reflect.DeepEqual(pairs.Items[1], []any{"option", "manual"}) {
		t.Fatalf("pairs = %#v", pairs)
	}
}

func TestAliasExpansionLimitAppliesToDocumentsAndFrontmatter(t *testing.T) {
	raw := []byte(`a: &a [one, two, three, four, five]
b: &b [*a, *a, *a, *a, *a]
c: &c [*b, *b, *b, *b, *b]
d: &d [*c, *c, *c, *c, *c]
e: &e [*d, *d, *d, *d, *d]
f: [*e, *e, *e, *e, *e]
`)
	for name, parse := range map[string]func([]byte) (any, error){"document": ParseDocument, "frontmatter": Parse} {
		if _, err := parse(raw); err == nil || !strings.Contains(err.Error(), "too many YAML alias expansions") {
			t.Errorf("%s expansion error = %v", name, err)
		}
	}
}
