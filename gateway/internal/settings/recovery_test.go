package settings

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

func TestConfigPathAndStoreRecoverAfterReadFailure(t *testing.T) {
	t.Setenv("HOME", "")
	if path, err := ConfigPath(""); err == nil || path != "" {
		t.Fatalf("missing home = %q, %v", path, err)
	}
	if path, err := ConfigPath("~/isolated"); err == nil || path != "" {
		t.Fatalf("unexpanded home = %q, %v", path, err)
	}
	home := t.TempDir()
	t.Setenv("HOME", home)
	path, err := ConfigPath("")
	if err != nil || path != filepath.Join(home, ".wing", "core", "config.yaml") {
		t.Fatalf("config path = %q, %v", path, err)
	}
	failure := boot(path, func(string, []byte) error { return os.ErrPermission })
	if failure.OK() || failure.Reason != MissingFile || len(failure.Problems) != 1 ||
		failure.Problems[0].Hint == nil || !strings.Contains(failure.Detail, os.ErrPermission.Error()) {
		t.Fatalf("template failure = %+v", failure)
	}
	if err := os.MkdirAll(path, 0o700); err != nil {
		t.Fatal(err)
	}
	store := NewStore(path)
	if boot := Boot(path); boot.Reason != ParseError || boot.Endpoint != nil {
		t.Fatalf("directory boot = %+v", boot)
	}
	if _, err := store.ReadDocument(); err == nil {
		t.Fatal("unreadable document reported as absent")
	}
	if _, _, err := store.Status(); err == nil {
		t.Fatal("unreadable status reported as absent")
	}
	if _, err := store.Save(map[string]any{}, nil); err == nil {
		t.Fatal("save ignored unreadable document")
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	writeFixture(t, path, validYAML)
	doc, err := store.ReadDocument()
	if err != nil {
		t.Fatal(err)
	}
	doc.Values["yolo"] = true
	result, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK || !result.Config.Yolo() {
		t.Fatalf("recovered save = %+v, %v", result, err)
	}
	if fp, problems, err := store.Status(); err != nil || fp != result.Fingerprint || len(problems) != 0 {
		t.Fatalf("recovered status = %s, %v, %v", fp, problems, err)
	}
}

func TestCyclicRuntimeValueRejectedButOpaqueGraphSurvivesRepair(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	const graph = `future: &loop [*loop, !!set {fast: null}, !!set {}, [], !!binary YWJj, 2025-01-02, .nan, .inf, -.inf, 1.0e+20]
`
	text := strings.Replace(validYAML, "{thinking: {enabled: on, rate: 1.0}}", "{loop: &cycle [*cycle]}", 1) + graph
	writeFixture(t, path, text)
	boot := Boot(path)
	if boot.OK() || boot.Reason != InvalidConfig || !strings.Contains(boot.Detail, "循环") {
		t.Fatalf("cycle = %+v", boot)
	}
	doc := readSettings(t, path)
	if len(doc.Problems) != 1 || doc.Problems[0].Path != nil || doc.Problems[0].Kind != InvalidValue {
		t.Fatalf("problems = %+v", doc.Problems)
	}
	store := NewStore(path)
	result, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || result.OK || result.BackupPath != nil || readFixture(t, path) != text ||
		!reflect.DeepEqual(result.Problems, doc.Problems) {
		t.Fatalf("unrepaired cycle = %+v, %v", result, err)
	}
	provider := doc.Values["providers"].([]any)[0].(map[string]any)
	provider["extra_body"] = map[string]any{"loop": []any{"repaired"}}
	result, err = store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK || result.BackupPath == nil || readFixture(t, *result.BackupPath) != text ||
		!slices.Equal(result.Changed, []string{"providers[0].extra_body"}) {
		t.Fatalf("repair = %+v, %v", result, err)
	}
	if !Boot(path).OK() {
		t.Fatal("repaired file did not boot")
	}
	parsed, err := yamlvalue.ParseDocument([]byte(readFixture(t, path)))
	if err != nil {
		t.Fatal(err)
	}
	var loop *yamlvalue.Reference
	for _, entry := range parsed.(yamlvalue.Mapping) {
		if entry.Key == "future" {
			loop, _ = entry.Value.(*yamlvalue.Reference)
		}
	}
	if loop == nil {
		t.Fatal("opaque graph lost its anchor")
	}
	items, ok := loop.Target.([]any)
	if !ok || len(items) != 10 || items[0] != loop || string(items[4].([]byte)) != "abc" {
		t.Fatal("opaque cycle did not survive repair")
	}
	again := readSettings(t, path)
	saved, err := store.Save(again.Values, &again.Fingerprint)
	if err != nil || !saved.OK || len(saved.Changed) != 0 || saved.Fingerprint != result.Fingerprint {
		t.Fatalf("repeat save = %+v, %v", saved, err)
	}
}

func TestHostSecretAndDiffUseExactMapKey(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	const alias = "dev.\"a\u2028\u2029\\u2029"
	const prefix = "fleet.hosts[\"dev.\\\"a\u2028\u2029\\\\u2029\"]"
	before := validYAML + `fleet:
  enabled: false
  hosts:
    "dev.\"a\u2028\u2029\\u2029": {api_key: fixture-host-key, port: 1200}
    other: {api_key: other-fixture-key}
`
	writeFixture(t, path, before)
	doc := readSettings(t, path)
	hosts := doc.Values["fleet"].(map[string]any)["hosts"].(map[string]any)
	host := hosts[alias].(map[string]any)
	if host["api_key"] != nil || doc.Secrets[prefix+".api_key"].State != "set" {
		t.Fatalf("unexpected secret paths = %+v", doc.Secrets)
	}
	host["port"] = json.Number("65536")
	store := NewStore(path)
	rejected, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || rejected.OK || len(rejected.Problems) != 1 || rejected.Problems[0].Path == nil ||
		*rejected.Problems[0].Path != prefix+".port" || readFixture(t, path) != before {
		t.Fatalf("rejection = %+v, %v", rejected, err)
	}
	host["port"] = json.Number("65535")
	saved, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !saved.OK || !slices.Equal(saved.Changed, []string{prefix + ".port"}) {
		t.Fatalf("corrected save = %+v, %v", saved, err)
	}
	reloaded := Boot(path)
	if !reloaded.OK() {
		t.Fatalf("reload = %v", reloaded.Problems)
	}
	actual := reloaded.Config.Fleet().Hosts
	if actual[alias].APIKey != "fixture-host-key" || actual[alias].Port == nil || *actual[alias].Port != 65535 ||
		actual["other"].APIKey != "other-fixture-key" {
		t.Fatal("host edit lost or exchanged credentials")
	}
	var conflict *ConflictError
	if _, err = store.Save(doc.Values, &doc.Fingerprint); !errors.As(err, &conflict) ||
		!strings.Contains(err.Error(), saved.Fingerprint) {
		t.Fatalf("stale save = %v", err)
	}
}

func TestCurrentProblemsOverrideSetupDiagnostics(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, "providers: [\n")
	initial := Boot(path)
	writeFixture(t, path, "# empty\n")
	empty := Boot(path)
	if empty.Reason != InvalidConfig || !strings.Contains(empty.Detail, "empty") {
		t.Fatalf("empty file = %+v", empty)
	}
	writeFixture(t, path, "!!set {not-a-config: null}\n")
	disk := readSettings(t, path)
	if len(disk.Problems) != 1 || !strings.Contains(disk.Problems[0].Message, "set") {
		t.Fatalf("invalid root = %+v", disk.Problems)
	}
	if len(initial.Problems) != 1 || initial.Problems[0].Path != nil {
		t.Fatalf("setup problems = %+v", initial.Problems)
	}
	setup := append(initial.Problems, empty.Problems...)
	if got := MergeProblems(disk.Problems, setup); !reflect.DeepEqual(got, append(slices.Clone(disk.Problems), empty.Problems...)) {
		t.Fatalf("merged = %+v", got)
	}
}
