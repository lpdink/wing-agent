package settings

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"sync"
	"testing"
)

func readFixture(t *testing.T, path string) string {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

func readSettings(t *testing.T, path string) Document {
	t.Helper()
	doc, err := ReadDocument(path)
	if err != nil {
		t.Fatal(err)
	}
	return doc
}

func TestSparseDocumentSave(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	original := "# old user comment\n" + validYAML + "gateway:\n  port: 1234\n  dev.note: on\nroot_extra: {12: [on, 'on', 01, 0o12, 1e3, 1.0e+3]}\n"
	writeFixture(t, path, original)
	store := NewStore(path)
	current := readSettings(t, path)
	if current.Fingerprint != Fingerprint([]byte(original)) || current.ConfigPath != path || len(current.Problems) != 0 {
		t.Fatalf("current document = %+v", current)
	}
	if encoded, err := json.Marshal(current); err != nil || strings.Contains(string(encoded), "probe-test-key") {
		t.Fatalf("document exposed a secret: %s (%v)", encoded, err)
	}
	state := current.Secrets["providers[0].api_key"]
	if state.State != "set" || state.Hint == nil || *state.Hint != "-key" {
		t.Fatalf("secret state = %+v", state)
	}
	current.Values["gateway"] = map[string]any{}
	current.Values["log"] = map[string]any{}
	agent := current.Values["agents"].([]any)[0].(map[string]any)
	agent["system_prompt"] = "[unclosed"
	agent["max_turns"] = nil
	agent["tools"] = []any{"on"}
	result, err := store.Save(current.Values, &current.Fingerprint)
	if err != nil || !result.OK || result.Config == nil || result.BackupPath == nil || len(result.Warnings) != 0 {
		t.Fatalf("save result = %+v, %v", result, err)
	}
	if !reflect.DeepEqual(result.Changed, []string{"agents[0].system_prompt", "agents[0].tools[0]", "agents[0].max_turns", "gateway.port"}) ||
		!reflect.DeepEqual(result.RestartRequired, []string{"gateway.port"}) {
		t.Fatalf("save diffs = %v, restart = %v", result.Changed, result.RestartRequired)
	}
	written := readFixture(t, path)
	if readFixture(t, *result.BackupPath) != original || result.Fingerprint != Fingerprint([]byte(written)) {
		t.Fatal("backup or fingerprint differs from raw bytes")
	}
	for _, text := range []string{`system_prompt: "[unclosed"`, "max_turns: null", "log: {}", "dev.note: true", "# max_bytes: 4718592", "# remote_tool_timeout: 1800.0"} {
		if !strings.Contains(written, text) {
			t.Fatalf("missing %q in emitted YAML", text)
		}
	}
	view := readSettings(t, path)
	if !reflect.DeepEqual(view.Values["log"], map[string]any{}) || len(view.Problems) != 0 {
		t.Fatalf("saved document = %+v", view)
	}
	again, err := store.Save(view.Values, &view.Fingerprint)
	if err != nil || !again.OK || len(again.Changed) != 0 || again.Fingerprint != result.Fingerprint || readFixture(t, path) != written {
		t.Fatalf("no-op save = %+v, %v", again, err)
	}
	delete(view.Values, "gateway")
	result, err = store.Save(view.Values, &again.Fingerprint)
	if err != nil || !result.OK || len(result.Changed) != 0 || !strings.HasSuffix(readFixture(t, path), "dev.note: true\n") {
		t.Fatalf("orphan key save = %+v, %v", result, err)
	}
}

func TestDocumentConflictAndRepair(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	store := NewStore(path)
	missing := readSettings(t, path)
	if missing.Fingerprint != AbsentFingerprint || len(missing.Problems) != 4 {
		t.Fatalf("missing document = %+v", missing)
	}
	bad := "providers: [\n"
	writeFixture(t, path, bad)
	broken := readSettings(t, path)
	if broken.Fingerprint != Fingerprint([]byte(bad)) || len(broken.Problems) != 1 || broken.Problems[0].Path != nil {
		t.Fatalf("bad document = %+v", broken)
	}
	var conflict *ConflictError
	if _, err := store.Save(missing.Values, &missing.Fingerprint); !errors.As(err, &conflict) || conflict.Fingerprint != broken.Fingerprint {
		t.Fatalf("conflict = %v", err)
	}
	parsed, err := parseConfig([]byte(validYAML))
	if err != nil {
		t.Fatal(err)
	}
	incoming := splitKnown(catalog, parsed, "", nil).(map[string]any)
	result, err := store.Save(incoming, &broken.Fingerprint)
	if err != nil || !result.OK || result.BackupPath == nil || readFixture(t, *result.BackupPath) != bad || len(result.Warnings) != 1 {
		t.Fatalf("repair = %+v, %v", result, err)
	}
}

const twoProviders = `providers:
  - name: first
    base_url: http://127.0.0.1:1/v1
    api_key: first-secret
    models: [{name: first-model}]
  - name: second
    base_url: http://127.0.0.1:1/v1
    api_key: second-secret
    models: [{name: second-model}]
agents: [{name: default, model: second-model}]
`

func TestSecretIdentityAndUnclaimedSlots(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, twoProviders)
	store := NewStore(path)
	current := readSettings(t, path)
	providers := current.Values["providers"].([]any)
	current.Values["providers"] = []any{providers[1], map[string]any{
		"name": "third", "base_url": "http://127.0.0.1:1/v1", "api_key": nil,
		"models": []any{map[string]any{"name": "third-model"}},
	}}
	result, err := store.Save(current.Values, &current.Fingerprint)
	if err != nil || result.OK || len(result.Problems) != 1 || *result.Problems[0].Path != "providers[1].api_key" ||
		len(result.Warnings) != 1 || !strings.Contains(result.Warnings[0], "已移除") || readFixture(t, path) != twoProviders {
		t.Fatalf("unclaimed secret = %+v, %v", result, err)
	}
	current.Values["providers"] = []any{providers[1]}
	result, err = store.Save(current.Values, &current.Fingerprint)
	if err != nil || !result.OK || len(result.Warnings) != 0 {
		t.Fatalf("save matching identity = %+v, %v", result, err)
	}
	provider, _ := result.Config.LookupProvider("second")
	if provider.APIKey != "second-secret" {
		t.Fatal("provider did not retain its own key")
	}
	current = readSettings(t, path)
	current.Values["providers"].([]any)[0].(map[string]any)["name"] = "renamed"
	result, err = store.Save(current.Values, &current.Fingerprint)
	if err != nil || !result.OK || len(result.Warnings) != 1 || !strings.Contains(result.Warnings[0], "按位置保留") {
		t.Fatalf("save renamed identity = %+v, %v", result, err)
	}
}

func TestConcurrentSaveAndNumericTypeChange(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, strings.Replace(validYAML, "api_key: probe-test-key", "api_key: probe-test-key\n    timeout_total: 100", 1))
	store := NewStore(path)
	current := readSettings(t, path)
	current.Values["providers"].([]any)[0].(map[string]any)["timeout_total"] = json.Number("100.0")
	var group sync.WaitGroup
	outcomes := make(chan string, 2)
	for range 2 {
		group.Go(func() {
			result, err := store.Save(current.Values, &current.Fingerprint)
			if err == nil && result.OK && slices.Equal(result.Changed, []string{"providers[0].timeout_total"}) {
				outcomes <- "saved"
				return
			}
			var conflict *ConflictError
			if errors.As(err, &conflict) {
				outcomes <- "conflict"
				return
			}
			outcomes <- "unexpected"
		})
	}
	group.Wait()
	statuses := []string{<-outcomes, <-outcomes}
	slices.Sort(statuses)
	if !slices.Equal(statuses, []string{"conflict", "saved"}) || !strings.Contains(readFixture(t, path), "timeout_total: 100.0") {
		t.Fatalf("concurrent save = %v", statuses)
	}
}
