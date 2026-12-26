package yamlvalue

import (
	"encoding/json"
	"math"
	"reflect"
	"strings"
	"testing"
)

// These cases exercise YAML 1.1 constructs used by Python's safe loader for
// configuration and resource frontmatter.
func TestCoverageYAML11Scalars(t *testing.T) {
	for _, test := range []struct {
		value string
		want  any
	}{
		{"yes", true}, {"OFF", false}, {`"on"`, "on"}, {"null", nil},
		{"-0xA_B", -171}, {"0b1010", 10}, {"017", 15}, {"1:02:03", 3723},
		{"9223372036854775808", json.Number("9223372036854775808")},
		{"-1:02.5", -62.5}, {"1.0e+3", 1000.0}, {"1e3", "1e3"},
		{"2025-01-02", Timestamp{ISO: "2025-01-02", Text: "2025-01-02"}},
		{"2025-1-2t3:04:05.12-4", Timestamp{ISO: "2025-01-02T03:04:05.120000-04:00", Text: "2025-01-02 03:04:05.120000-04:00"}},
		{"2025-01-02T03:04:05.0Z", Timestamp{ISO: "2025-01-02T03:04:05+00:00", Text: "2025-01-02 03:04:05+00:00"}},
		{"!!binary 'a G\tV s b G 8='", []byte("hello")},
	} {
		t.Run(test.value, func(t *testing.T) {
			got, err := Parse([]byte(test.value))
			if err != nil || !reflect.DeepEqual(got, test.want) {
				t.Fatalf("decoded %T %#v, want %T %#v (%v)", got, got, test.want, test.want, err)
			}
		})
	}
	for _, test := range []struct {
		input string
		want  string
	}{
		{".NaN", "nan"}, {"+.Inf", "inf"}, {"-.Inf", "-inf"}, {"1.0", "1.0"},
		{"yes", "True"}, {"off", "False"}, {"~", "None"}, {"0x2a", "42"},
		{"2025-01-02T03:04:05Z", "2025-01-02 03:04:05+00:00"},
	} {
		value, err := Parse([]byte(test.input))
		if err != nil || String(value) != test.want {
			t.Errorf("string for %q = %q, %v, want %q", test.input, String(value), err, test.want)
		}
		if test.want == "nan" && !math.IsNaN(value.(float64)) {
			t.Errorf("%q did not decode to NaN: %#v", test.input, value)
		}
	}
}

func TestCoverageYAMLMergeAndTaggedCollections(t *testing.T) {
	const input = `first: &first {shared: first, inherited: yes}
second: &second {shared: second, also: off}
merged: {<<: [*first, *second], inherited: manual}
set: !!set {alpha: null, beta: null}
pairs: !!pairs [{key: 1}, {key: 2}]
ordered: !!omap [{first: A}, {second: B}]
keys: {true: bool, 1: integer, 1.0: float, !!binary YQ==: prior, !!binary YQ==: final}
`
	value, err := Parse([]byte(input))
	if err != nil {
		t.Fatal(err)
	}
	root := value.(Mapping)
	checks := Mapping{
		{"merged", Mapping{{"shared", "first"}, {"also", false}, {"inherited", "manual"}}},
		{"set", Set{"alpha", "beta"}},
		{"pairs", []any{[]any{"key", 1}, []any{"key", 2}}},
		{"ordered", []any{[]any{"first", "A"}, []any{"second", "B"}}},
		{"keys", Mapping{{true, "float"}, {[]byte("a"), "final"}}},
	}
	for i, want := range checks {
		if got := root[i+2]; !reflect.DeepEqual(got, want) {
			t.Errorf("%v: got %#v, want %#v", want.Key, got, want)
		}
	}
}

func TestCoverageYAMLRejectsInvalidDocumentsWithoutLeakingInput(t *testing.T) {
	for _, test := range []struct {
		input string
		want  string
	}{
		{"\xff", "invalid UTF-8"},
		{"password: 'SECRET", "syntax error"},
		{"first: 1\n---\nsecond: 2", "expected one YAML document"},
		{"&node [*node]", "recursive YAML alias"},
		{"!custom {x: 1}", "unsupported YAML mapping tag"},
		{"!custom [1]", "unsupported YAML sequence tag"},
		{"!!omap [{x: 1, y: 2}]", "requires singleton entries"},
		{"{<<: 5}", "YAML merge requires a mapping"},
		{"{<<: [{x: 1}, 5]}", "YAML merge requires a mapping"},
		{"{<<: !secret value}", "invalid YAML scalar tag or value"},
		{"{[a, b]: x}", "invalid YAML mapping key"},
		{"{!secret key: value}", "invalid YAML scalar tag or value"},
		{"plain: !secret value", "invalid YAML scalar tag or value"},
		{"[!secret value]", "invalid YAML scalar tag or value"},
		{"!!bool y", "invalid YAML scalar tag or value"},
		{"!!float 1:no", "invalid YAML scalar tag or value"},
		{"!!int 1:no", "invalid YAML scalar tag or value"},
		{"!!timestamp 2025-12-35T01:02:03Z", "invalid YAML scalar tag or value"},
		{"!!timestamp bogus", "invalid YAML scalar tag or value"},
		{"!!binary ???", "invalid YAML scalar tag or value"},
	} {
		t.Run(test.input, func(t *testing.T) {
			_, err := Parse([]byte(test.input))
			if err == nil || !strings.Contains(err.Error(), test.want) || strings.Contains(err.Error(), "SECRET") {
				t.Fatalf("decode error %v, want %q without document values", err, test.want)
			}
		})
	}
	if value, err := Parse([]byte("# only a comment\n")); err != nil || value != nil {
		t.Fatalf("empty file: %#v, %v", value, err)
	}
}
