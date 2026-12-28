package settings

import (
	"encoding/json"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestModelRenameRequiresUniqueIDsAndPreservesRunningSnapshot(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, twoProviders)
	running := Boot(path).Config
	doc := readSettings(t, path)
	providers := doc.Values["providers"].([]any)
	first := providers[0].(map[string]any)
	second := providers[1].(map[string]any)
	first["models"] = []any{map[string]any{"name": "shared", "id": "public"}}
	second["models"] = []any{map[string]any{"name": "shared", "id": "public"}}
	second["protocol"] = "anthropic"
	second["extra_body"] = map[string]any{"thinking": map[string]any{"type": "enabled"}}
	first["extra_body"] = map[string]any{"enable_thinking": json.Number("0")}
	store := NewStore(path)
	result, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || result.OK || len(result.Problems) != 2 || readFixture(t, path) != twoProviders {
		t.Fatalf("ambiguous rename = %+v, %v", result, err)
	}
	duplicate, stale := result.Problems[0], result.Problems[1]
	if duplicate.Kind != Duplicate || duplicate.Path == nil || *duplicate.Path != "providers[1].models[0].id" ||
		!strings.Contains(duplicate.Message, "'first'") || !strings.Contains(duplicate.Message, "'second'") ||
		stale.Kind != UnknownReference || stale.Path == nil || *stale.Path != "agents[0].model" {
		t.Fatalf("rename diagnostics = %+v", result.Problems)
	}
	second["models"] = []any{map[string]any{"name": "shared", "id": "alternate", "display_name": "Alt"}}
	agent := doc.Values["agents"].([]any)[0].(map[string]any)
	agent["model"] = "alternate"
	agent["skills"] = []any{"local/SKILL.md"}
	result, err = store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK {
		t.Fatalf("corrected rename = %+v, %v", result, err)
	}
	saved := result.Config
	if _, err := saved.RequireModel("shared"); err == nil ||
		!strings.Contains(err.Error(), "'public' (provider 'first') and 'alternate' (provider 'second')") {
		t.Fatalf("ambiguous call name = %v", err)
	}
	selected, err := saved.RequireAgent(nil)
	if err != nil || selected.Model != "alternate" || !slices.Equal(selected.Skills, []string{"local/SKILL.md"}) {
		t.Fatalf("default template = %+v, %v", selected, err)
	}
	selected.Skills[0] = "modified"
	named, err := saved.RequireAgent(&selected.Name)
	if err != nil || !slices.Equal(named.Skills, []string{"local/SKILL.md"}) {
		t.Fatalf("named template = %+v, %v", named, err)
	}
	model, err := saved.RequireModel(named.Model)
	if err != nil || model.Name != "shared" || model.ProviderName != "second" {
		t.Fatalf("model = %+v, %v", model, err)
	}
	label := model.Spec.VisibleDisplayName()
	if label == nil || *label != "Alt" {
		t.Fatalf("display name = %v", label)
	}
	*label = "modified"
	if *model.Spec.DisplayName != "Alt" {
		t.Fatal("mutable display label escaped")
	}
	primary, firstOK := saved.LookupProvider("first")
	alternate, secondOK := saved.LookupProvider("second")
	if !firstOK || !secondOK || primary.ConfiguredThinking() || !alternate.ConfiguredThinking() {
		t.Fatal("provider thinking settings crossed during rename")
	}
	if old := running.DefaultAgent(); old.Model != "second-model" || len(old.Skills) != 0 {
		t.Fatalf("running agent changed = %+v", old)
	}
	if _, ok := running.Identify("second", "shared"); ok {
		t.Fatal("new call name visible in old snapshot")
	}
	if id, ok := running.Identify("second", "second-model"); !ok || id != "second-model" {
		t.Fatalf("old identity = %q, %t", id, ok)
	}
}

func TestTypedEditReportsAllInvalidFieldsBeforeRetry(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML)
	doc := readSettings(t, path)
	provider := doc.Values["providers"].([]any)[0].(map[string]any)
	provider["max_connections"] = json.Number("9223372036854775808")
	provider["explicit_cache_mode"] = "sometimes"
	provider["timeout_total"] = []any{}
	provider["image_max_bytes"] = json.Number("0")
	doc.Values["memory"] = map[string]any{"index_history": "true", "dream_idle_seconds": "60"}
	doc.Values["fleet"] = map[string]any{
		"enabled": false,
		"hosts": map[string]any{
			"stage": map[string]any{"user": "", "api_key": "invalid\nfixture"},
		},
	}
	store := NewStore(path)
	result, err := store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || result.OK || result.Fingerprint != doc.Fingerprint || result.BackupPath != nil ||
		readFixture(t, path) != validYAML {
		t.Fatalf("invalid save = %+v, %v", result, err)
	}
	var paths []string
	for _, problem := range result.Problems {
		if problem.Kind != InvalidValue || problem.Path == nil || strings.Contains(problem.Message, "fixture") {
			t.Fatalf("unsafe diagnostic = %+v", problem)
		}
		paths = append(paths, *problem.Path)
	}
	want := []string{
		"providers[0].timeout_total", "providers[0].max_connections",
		"providers[0].explicit_cache_mode", "providers[0].image_max_bytes",
		"memory.dream_idle_seconds", "memory.index_history", "fleet.hosts.stage.user", "fleet.hosts.stage.api_key",
	}
	if !slices.Equal(paths, want) {
		t.Fatalf("problem paths = %v, want %v", paths, want)
	}
	provider["max_connections"] = json.Number("32.0")
	provider["explicit_cache_mode"] = "OFF"
	provider["timeout_total"] = "15.25"
	provider["image_max_bytes"] = json.Number("4096")
	doc.Values["memory"] = map[string]any{"index_history": true, "dream_idle_seconds": json.Number("60")}
	doc.Values["fleet"] = map[string]any{"enabled": "no"}
	doc.Values["steer"] = "yes"
	result, err = store.Save(doc.Values, &doc.Fingerprint)
	if err != nil || !result.OK {
		t.Fatalf("retry = %+v, %v", result, err)
	}
	effective := result.Config.Values()
	actual := effective.Providers[0]
	if actual.ExplicitCacheMode || actual.MaxConnections == nil || *actual.MaxConnections != 32 ||
		actual.TimeoutTotal != 15.25 || actual.ImageMaxBytes == nil || *actual.ImageMaxBytes != 4096 || !effective.Steer ||
		effective.Fleet.Enabled || !effective.Memory.IndexHistory || effective.Memory.DreamIdleSeconds == nil ||
		*effective.Memory.DreamIdleSeconds != 60 {
		t.Fatal("retry did not apply validated field types")
	}
	persisted := readSettings(t, path).Values["providers"].([]any)[0].(map[string]any)
	if persisted["max_connections"] != json.Number("32.0") || persisted["explicit_cache_mode"] != "OFF" ||
		persisted["timeout_total"] != "15.25" {
		t.Fatal("effective values replaced editor types on disk")
	}
}
