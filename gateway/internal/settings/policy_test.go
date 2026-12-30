package settings

import (
	"encoding/json"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestUnknownSettingsAreOnlyOpaqueExtras(t *testing.T) {
	for _, test := range []struct {
		name, extra string
	}{
		{"absent", ""},
		{"empty", "hooks: []\nsafe_command_patterns: []\n"},
		{"null", "hooks: null\nsafe_command_patterns: ''\n"},
		{"nested", "gateway: {hooks: [private]}\n"},
		{"merged", "base: &base {hooks: [private]}\n<<: *base\n"},
		{"alias", "base: &base [private]\nsafe_command_patterns: *base\n"},
		{"malformed", "hooks: {private: true}\nsafe_command_patterns: private\n"},
		{"future", "future: {private: [on, 9223372036854775809]}\n"},
	} {
		t.Run(test.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "config.yaml")
			original := validYAML + test.extra
			writeFixture(t, path, original)
			boot := Boot(path)
			if !boot.OK() || len(boot.Problems) != 0 {
				t.Fatalf("boot: %+v", boot)
			}
			doc := readSettings(t, path)
			for _, v := range []any{DescribeSchema("fixture", path), boot.Config.Values(), doc} {
				data, err := json.Marshal(v)
				if err != nil || strings.Contains(string(data), "private") || strings.Contains(string(data), "safe_command_patterns") || strings.Contains(string(data), "hooks") {
					t.Fatalf("active projection: %T, %v", v, err)
				}
			}
			before, err := readDisk(path)
			if err != nil {
				t.Fatal(err)
			}
			doc.Values["steer"] = true
			saved, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
			if err != nil || !saved.OK || saved.Warnings == nil || len(saved.Warnings) != 0 || !slices.Equal(saved.Changed, []string{"steer"}) || !saved.Config.Values().Steer {
				t.Fatalf("save: %+v, %v", saved, err)
			}
			if data, err := json.Marshal(saved); err != nil || !strings.Contains(string(data), `"warnings":[]`) || strings.Contains(string(data), "private") {
				t.Fatalf("save receipt: %s, %v", data, err)
			}
			after, err := readDisk(path)
			if err != nil || !slices.EqualFunc(before.extra, after.extra, func(a, b extraKey) bool {
				return a.key == b.key && a.parent == b.parent && equalDiskValues(a.value, b.value)
			}) {
				t.Fatalf("lost extras: %v", err)
			}
			if readFixture(t, path+".bak") != original || Boot(path).Config.Yolo() {
				t.Fatal("backup or effective permissions changed")
			}
		})
	}
}

func TestStalePolicyEditsCannotActivateOrInsertRemovedSettings(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML)
	doc := readSettings(t, path)
	doc.Values["safe_command_patterns"] = []any{".*"}
	doc.Values["hooks"] = []any{"private-file"}
	saved, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
	if err != nil || !saved.OK || len(saved.Changed) != 0 || saved.Warnings == nil || len(saved.Warnings) != 0 {
		t.Fatalf("save: %+v, %v", saved, err)
	}
	if data, _ := json.Marshal(saved); strings.Contains(string(data), "private-file") || strings.Contains(string(data), "safe_command_patterns") {
		t.Fatalf("save receipt echoed stale keys: %s", data)
	}
	if written := readFixture(t, path); strings.Contains(written, "safe_command_patterns") || strings.Contains(written, "hooks") || strings.Contains(written, "private-file") {
		t.Fatalf("stale keys were inserted:\n%s", written)
	}
	if next := Boot(path); !next.OK() || next.Config.Yolo() {
		t.Fatalf("boot: %+v", next)
	}
}

func TestPolicyNumericEditsDoNotRoundPermissionsOrProviderParameters(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	const exact = "0.12345678901234567890123456789"
	const body = "{z: [9007199254740993, 9223372036854775809, 1.0e-400], a: " + exact + "}"
	original := strings.Replace(validYAML, "{thinking: {enabled: on, rate: 1.0}}", body, 1) + "future: " + exact + "\nsafe_command_patterns: [private]\n"
	writeFixture(t, path, original)
	doc := readSettings(t, path)
	store := NewStore(path)
	for _, invalid := range []json.Number{"1.00000000000000001", "1e-400"} {
		doc.Values["yolo"] = invalid
		if result, err := store.Save(doc.Values, &doc.Fingerprint); err != nil || result.OK || len(result.Problems) != 1 || *result.Problems[0].Path != "yolo" || readFixture(t, path) != original {
			t.Fatalf("inexact permission accepted for %s: %+v %v", invalid, result, err)
		}
	}
	doc.Values["yolo"] = false
	saved, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !saved.OK || !slices.Equal(saved.Changed, []string{"yolo"}) {
		t.Fatalf("save: %+v %v", saved, err)
	}
	for _, cfg := range []*Config{saved.Config, Boot(path).Config} {
		body := cfg.Values().Providers[0].extraBodyValues()
		if body["a"] != json.Number(exact) || !slices.Equal(body["z"].([]any), []any{json.Number("9007199254740993"), json.Number("9223372036854775809"), json.Number("1.0e-400")}) {
			t.Fatalf("provider parameters: %#v", body)
		}
	}
	if text := readFixture(t, path); strings.Count(text, exact) != 2 || strings.Index(text, "z:") > strings.Index(text, "a: "+exact) {
		t.Fatal("decimal precision or order lost in YAML")
	}
	for _, yolo := range []string{"1.00000000000000001", "1.0e-400"} {
		writeFixture(t, path, validYAML+"yolo: "+yolo+"\n")
		if boot := Boot(path); boot.OK() || len(boot.Problems) != 1 || *boot.Problems[0].Path != "yolo" {
			t.Fatalf("inexact permission in yaml: %+v", boot)
		}
	}
}

func TestPolicyIntegerNumberIsExact(t *testing.T) {
	for raw, want := range map[json.Number]int{
		"1.0": 1, "0.01E+2": 1, "-0.0e+5000": 0, "120e-1": 12,
		"9007199254740993.0":      9007199254740993,
		"-9223372036854775808.0":  -9223372036854775808,
		"92233720368547758070e-1": 9223372036854775807,
	} {
		if got, ok := asInt(raw); !ok || got != want {
			t.Errorf("asInt(%s) = %v, %t", raw, got, ok)
		}
	}
	for _, raw := range []json.Number{"1e9999999999999999", "1e-9999999999999999", "1.01e1", "1e-99", "-9223372036854775809.0", "9223372036854775808.0"} {
		if got, ok := asInt(raw); ok {
			t.Errorf("asInt(%s) = %v", raw, got)
		}
	}
}

func TestPolicyDecimalEditKeepsRuntimeAndDiskInSync(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML)
	doc := readSettings(t, path)
	provider := doc.Values["providers"].([]any)[0].(map[string]any)
	provider["extra_body"] = map[string]any{"precision": json.Number("1.23000000000000000001E8"), "tiny": json.Number("1e-400")}
	saved, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
	if err != nil || !saved.OK || !slices.Equal(saved.Changed, []string{"providers[0].extra_body"}) {
		t.Fatalf("save: %+v, %v", saved, err)
	}
	for _, cfg := range []*Config{saved.Config, Boot(path).Config} {
		body := cfg.Values().Providers[0].extraBodyValues()
		if body["precision"] != json.Number("1.23000000000000000001e+8") || body["tiny"] != json.Number("1.0e-400") {
			t.Fatalf("extra_body: %v", body)
		}
	}
}

func TestPolicyEquivalentEditorNumbersPreserveYAMLOrder(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	body := "{z: 1.0e+3, a: 0.1200}"
	writeFixture(t, path, strings.Replace(validYAML, "{thinking: {enabled: on, rate: 1.0}}", body, 1))
	doc := readSettings(t, path)
	provider := doc.Values["providers"].([]any)[0].(map[string]any)
	provider["extra_body"] = map[string]any{"a": json.Number("0.12"), "z": json.Number("1000.0")}
	saved, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
	if err != nil || !saved.OK || len(saved.Changed) != 0 {
		t.Fatalf("save: %+v %v", saved, err)
	}
	if !strings.Contains(readFixture(t, path), "z: 1.0e+3\n      a: 0.1200") {
		t.Fatal("rewrote unchanged provider options")
	}
	if equalDiskValues(json.Number("-0.0"), json.Number("0.0")) || equalDiskValues(json.Number("1.00000000000000001"), json.Number("1.0")) {
		t.Fatal("distinct decimals compare equal")
	}
}
