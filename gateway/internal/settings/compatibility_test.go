package settings

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
)

func TestMigratesNonStringTopLevelKeys(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	original := validYAML + "gateway: {port: 1234}\n4: unknown numeric\ntrue: unknown bool\n2026-12-09: unknown date\n"
	writeFixture(t, path, original)
	boot := Boot(path)
	if boot.OK() || boot.Endpoint == nil || boot.Endpoint.Port != 1234 || len(boot.Problems) != 1 {
		t.Fatalf("before repair = %+v", boot)
	}
	doc := readSettings(t, path)
	result, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK || len(result.Changed) != 0 || !Boot(path).OK() {
		t.Fatalf("repair = %+v, %v", result, err)
	}
	bytes := readFixture(t, path)
	for _, line := range []string{`"4": unknown numeric`, `"True": unknown bool`, `"2026-12-09": unknown date`} {
		if !strings.Contains(bytes, line) {
			t.Fatalf("missing rewritten key %q", line)
		}
	}
}

func TestYAMLMergeAndSecretStates(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, `defaults: &default
  base_url: http://127.0.0.1:1/v1
  api_key: source-key
providers:
  - <<: *default
    name: shared
    models: [{name: public}]
  - name: empty
    base_url: http://127.0.0.1:1/v1
    api_key: ''
    models: [{name: empty}]
  - name: absent
    base_url: http://127.0.0.1:1/v1
    models: [{name: absent}]
  - name: malformed
    base_url: http://127.0.0.1:1/v1
    api_key: {vendor: NO_DISCLOSURE}
    models: [{name: malformed}]
  - name: nil
    base_url: http://127.0.0.1:1/v1
    api_key: null
    models: [{name: nil}]
agents: [{name: default, model: public}]
`)
	doc := readSettings(t, path)
	for index, want := range []string{"set", "empty", "absent", "set", "empty"} {
		state := doc.Secrets[indexPath("providers", index)+".api_key"]
		if state.State != want {
			t.Fatalf("secret state %d = %+v, want %s", index, state, want)
		}
	}
	if data, err := json.Marshal(doc); err != nil || strings.Contains(string(data), "NO_DISCLOSURE") || strings.Contains(string(data), "source-key") {
		t.Fatal("secret content reached the document view")
	}
	if len(doc.Problems) != 3 {
		t.Fatalf("expected a missing, malformed and null credential problem, got %+v", doc.Problems)
	}
}

func TestSchemaDetachedDefaultsAndPaths(t *testing.T) {
	wingHome := t.TempDir()
	t.Setenv("HOME", wingHome)
	path, err := ConfigPath("~/isolated")
	if err != nil || path != filepath.Join(wingHome, "isolated", "core", "config.yaml") {
		t.Fatalf("config path = %s, %v", path, err)
	}
	first := DescribeSchema("fixture", path)
	first.Root.child("providers").Element.child("protocol").Choices[0].Value = "edited"
	first.Groups[0].Members[0] = "edited"
	second := DescribeSchema("fixture", path)
	if second.Root.child("providers").Element.child("protocol").Choices[0].Value != "openai" || second.Groups[0].Members[0] != "providers" {
		t.Fatal("returned settings schema shares state")
	}
	if first.Version != "fixture" || first.ConfigPath != path {
		t.Fatalf("schema has incorrect path or version: %+v", first)
	}
	writeFixture(t, path, validYAML+"gateway: {auth: {enabled: true, keys: [{key: gateway-secret, role: tool_runtime}, {key: gateway-secret}]}}\n")
	boot := Boot(path)
	if !boot.OK() {
		t.Fatalf("boot = %+v", boot)
	}
	if role, ok := boot.Config.Gateway().Auth.Verify("gateway-secret"); !ok || role != "tool_runtime" {
		t.Fatalf("verify role = %q, %t", role, ok)
	}
	if _, ok := boot.Config.Gateway().Auth.Verify("wrong"); ok {
		t.Fatal("incorrect credential verified")
	}
}

func TestBackupFailureLeavesConfigBytesAndPermissions(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML)
	if err := os.Chmod(path, 0o640); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path+".bak", 0o700); err != nil {
		t.Fatal(err)
	}
	current := readSettings(t, path)
	current.Values["gateway"] = map[string]any{"port": 1234}
	store := NewStore(path)
	if _, err := store.Save(current.Values, &current.Fingerprint); err == nil || readFixture(t, path) != validYAML {
		t.Fatalf("backup error = %v", err)
	}
	if err := os.Remove(path + ".bak"); err != nil {
		t.Fatal(err)
	}
	result, err := store.Save(current.Values, &current.Fingerprint)
	if err != nil || !result.OK || !slices.Equal(result.RestartRequired, []string{"gateway.port"}) {
		t.Fatalf("save after repair = %+v, %v", result, err)
	}
	info, err := os.Stat(path)
	if err != nil || info.Mode().Perm() != 0o640 {
		t.Fatalf("expected preserved file mode: %v (%v)", info, err)
	}
}

func TestOpenEditorChoicesAreValidInBootAndSave(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	content := strings.Replace(validYAML, "    api_key: probe-test-key", "    api_key: probe-test-key\n    reasoning_effort: minimal", 1)
	content += "log: {level: debug}\ngateway: {auth: {keys: [{key: supported, role: custom}]}}\n"
	writeFixture(t, path, content)
	boot := Boot(path)
	if !boot.OK() {
		t.Fatalf("boot = %+v", boot)
	}
	doc := readSettings(t, path)
	store := NewStore(path)
	result, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK || len(result.Changed) != 0 {
		t.Fatalf("save open choices = %+v, %v", result, err)
	}
	effective := result.Config.Values()
	if effective.Providers[0].ReasoningEffort == nil || *effective.Providers[0].ReasoningEffort != "minimal" || effective.Log.Level != "debug" {
		t.Fatal("runtime string choice changed")
	}
	if role, ok := effective.Gateway.Auth.Verify("supported"); !ok || role != "custom" {
		t.Fatalf("role = %q, %t", role, ok)
	}
	provider := doc.Values["providers"].([]any)[0].(map[string]any)
	provider["protocol"] = "unknown-protocol"
	result, err = store.Save(doc.Values, &result.Fingerprint)
	if err != nil || result.OK || len(result.Problems) != 1 || *result.Problems[0].Path != "providers[0].protocol" {
		t.Fatalf("save invalid protocol = %+v, %v", result, err)
	}
}

func TestPreciseIntegerStringValidation(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	for _, test := range []struct {
		input string
		want  int
	}{
		{input: "1__0"},
		{input: "9007199254740993.0", want: 9007199254740993},
		{input: "9_007_199_254_740_993.00", want: 9007199254740993},
		{input: "1e3"},
		{input: "99999999999999999999999"},
	} {
		t.Run(test.input, func(t *testing.T) {
			text := strings.Replace(validYAML, "    api_key: probe-test-key", "    api_key: probe-test-key\n    max_connections: '"+test.input+"'", 1)
			writeFixture(t, path, text)
			boot := Boot(path)
			if test.want == 0 {
				if boot.OK() || len(boot.Problems) != 1 || *boot.Problems[0].Path != "providers[0].max_connections" {
					t.Fatalf("invalid boot = %+v", boot)
				}
				return
			}
			if !boot.OK() || *boot.Config.Values().Providers[0].MaxConnections != test.want {
				t.Fatalf("inexact boot = %+v, want %d", boot, test.want)
			}
			doc := readSettings(t, path)
			result, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
			if err != nil || !result.OK || *result.Config.Values().Providers[0].MaxConnections != test.want {
				t.Fatalf("inexact save = %+v, %v", result, err)
			}
		})
	}
}

func TestRoundTripYAMLCollectionsAndRuntimeMapKeys(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	longKey := strings.Repeat("x", 1025)
	extra := "    extra_body:\n" +
		"      nested: {true: v, null: z, 24: k, false: fallback, 'false': last}\n" +
		"      pairs: !!pairs [{a: 1}, {a: 2}]\n" +
		"      ? " + longKey + "\n      : long\n"
	text := strings.Replace(validYAML, "    extra_body: {thinking: {enabled: on, rate: 1.0}}\n", extra, 1)
	text += "future: {x: !!omap [{a: 1}, {b: 2}], y: !!pairs [{a: 1}, {a: 2}]}\n"
	writeFixture(t, path, text)
	store := NewStore(path)
	doc := readSettings(t, path)
	before := Boot(path)
	if !before.OK() {
		t.Fatalf("boot with map keys and pairs = %+v", before)
	}
	body := before.Config.Values().Providers[0].extraBodyValues()
	mapping := body["nested"].(map[string]any)
	if !reflect.DeepEqual(mapping, map[string]any{"true": "v", "null": "z", "24": "k", "false": "last"}) || body[longKey] != "long" {
		t.Fatalf("runtime map projection = %v", mapping)
	}
	wantPairs := []any{[]any{"a", json.Number("1")}, []any{"a", json.Number("2")}}
	if !reflect.DeepEqual(body["pairs"], wantPairs) {
		t.Fatalf("runtime pair shape = %#v", body["pairs"])
	}
	result, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || result.OK || len(result.Problems) != 1 || result.Problems[0].Kind != InvalidValue ||
		result.Problems[0].Hint == nil || !strings.Contains(*result.Problems[0].Hint, "!!omap") {
		t.Fatalf("pair sequences must be reported without rewriting: %+v, %v", result, err)
	}
	if readFixture(t, path) != text || result.BackupPath != nil || result.Fingerprint != doc.Fingerprint {
		t.Fatal("rejected save changed the disk transaction")
	}

	text = strings.ReplaceAll(strings.ReplaceAll(text, "!!pairs ", ""), "!!omap ", "")
	writeFixture(t, path, text)
	doc = readSettings(t, path)
	result, err = store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK || len(result.Changed) != 0 {
		t.Fatalf("save regular YAML collections = %+v, %v", result, err)
	}
	written := readFixture(t, path)
	if !strings.Contains(written, "? \""+longKey+"\"") {
		t.Fatal("long key was not emitted as explicit YAML")
	}
	disk, err := readDisk(path)
	if err != nil || disk.parseError != nil || len(disk.extra) != 1 {
		t.Fatalf("read saved extras = %+v, %v", disk, err)
	}
	future := projectValue(disk.extra[0].value).(map[string]any)
	if !reflect.DeepEqual(future["y"], []any{map[string]any{"a": json.Number("1")}, map[string]any{"a": json.Number("2")}}) ||
		!reflect.DeepEqual(future["x"], []any{map[string]any{"a": json.Number("1")}, map[string]any{"b": json.Number("2")}}) {
		t.Fatalf("saved extra shapes = %#v", future)
	}
}

func TestDateRepairReportsRestart(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML+"gateway: {host: 2026-01-02}\n")
	doc := readSettings(t, path)
	if len(doc.Problems) != 1 || *doc.Problems[0].Path != "gateway.host" {
		t.Fatalf("invalid date diagnostics = %+v", doc.Problems)
	}
	result, err := NewStore(path).Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK || !slices.Equal(result.Changed, []string{"gateway.host"}) || !slices.Equal(result.RestartRequired, result.Changed) {
		t.Fatalf("repair receipt = %+v, %v", result, err)
	}
}

func TestOrphanedUnknownFieldsCannotOverwriteConfiguration(t *testing.T) {
	for _, test := range []struct {
		name string
		text string
	}{
		{name: "known field", text: "yolo: false\ngateway: {yolo: true}\n"},
		{name: "duplicate orphan", text: "gateway: {future: first}\nlog: {future: second}\n"},
		{name: "orphan collides with root extra", text: "gateway: {future: first}\nfuture: second\n"},
	} {
		t.Run(test.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "config.yaml")
			before := validYAML + test.text
			writeFixture(t, path, before)
			doc := readSettings(t, path)
			delete(doc.Values, "gateway")
			delete(doc.Values, "log")
			store := NewStore(path)
			for range 2 {
				result, err := store.Save(doc.Values, &doc.Fingerprint)
				if err != nil || result.OK || len(result.Problems) != 1 || result.Problems[0].Kind != InvalidValue || result.Problems[0].Hint == nil ||
					!strings.Contains(*result.Problems[0].Hint, "重名") || result.Fingerprint != doc.Fingerprint {
					t.Fatalf("collision receipt = %+v, %v", result, err)
				}
			}
			if readFixture(t, path) != before || Boot(path).Config.Values().Yolo {
				t.Fatal("conflicted save changed effective configuration")
			}
			if _, err := os.Stat(path + ".bak"); !os.IsNotExist(err) {
				t.Fatalf("conflicted save created a backup: %v", err)
			}
		})
	}
}

func TestBootKeepsFileCreatedDuringTemplatePublish(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	result := boot(path, func(candidate string, template []byte) error {
		writeFixture(t, candidate, validYAML)
		return atomicCreate(candidate, template)
	})
	if !result.OK() || readFixture(t, path) != validYAML || readSettings(t, path).Fingerprint != Fingerprint([]byte(validYAML)) {
		t.Fatalf("concurrent config was overwritten: %+v", result)
	}
}
