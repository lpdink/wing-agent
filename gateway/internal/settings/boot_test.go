package settings

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

const validYAML = `providers:
  - name: probe
    base_url: http://127.0.0.1:12345/v1
    api_key: probe-test-key
    extra_body: {thinking: {enabled: on, rate: 1.0}}
    models:
      - id: probe-public
        name: probe-upstream
        capabilities: {vision: true}
agents:
  - name: base
    model: ' probe-public '
  - name: custom
    model: probe-public
    tools: [Read]
    default: true
`

func writeFixture(t *testing.T, path, config string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(config), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestDocumentRecognizesOnlyUneditedBootTemplate(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	check := func(want bool) {
		t.Helper()
		doc, err := ReadDocument(path)
		if err != nil || doc.InitialTemplate != want {
			t.Fatalf("initial_template = %v, want %v, err = %v", doc.InitialTemplate, want, err)
		}
	}
	check(false)
	if Boot(path).Reason != TemplateCreated {
		t.Fatal("missing first-run template")
	}
	check(true)
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if Boot(path).Reason != InvalidConfig {
		t.Fatal("unchanged empty template should still require setup")
	}
	check(true)
	for _, text := range []string{
		string(raw) + "# team profile\n", string(raw) + "team: sandbox\n",
		"providers: []\nagents: []\n", "providers: [broken", "", validYAML,
	} {
		writeFixture(t, path, text)
		check(false)
	}
}

func TestBootAndLookup(t *testing.T) {
	path := filepath.Join(t.TempDir(), "core", "config.yaml")
	boot := Boot(path)
	if boot.OK() || boot.Reason != TemplateCreated || len(boot.Problems) != 2 || boot.Endpoint != nil {
		t.Fatalf("first boot = %+v", boot)
	}
	if again := Boot(path); again.Reason != InvalidConfig || again.Endpoint == nil || *again.Endpoint != DefaultEndpoint() {
		t.Fatalf("second boot = %+v", again)
	}
	writeFixture(t, path, validYAML+"gateway: {host: 0.0.0.0, port: 0}\n")
	boot = Boot(path)
	if !boot.OK() || len(boot.Problems) != 0 || *boot.Endpoint != (Endpoint{Host: "0.0.0.0", Port: 0}) {
		t.Fatalf("valid boot = %+v", boot)
	}
	config := boot.Config
	model, ok := config.LookupModel(" probe-public ")
	if !ok || model.Name != "probe-upstream" || model.ProviderName != "probe" || !model.Spec.Capabilities.Vision ||
		model.Spec.ContextWindowTokens != 256000 || model.Spec.KeepRecentTokens != 50000 {
		t.Fatalf("model = %+v", model)
	}
	if _, err := config.RequireModel("probe-upstream"); err == nil || !strings.Contains(err.Error(), "call name of model id 'probe-public'") {
		t.Fatalf("model lookup error = %v", err)
	}
	if id, ok := config.Identify("probe", "probe-upstream"); !ok || id != "probe-public" {
		t.Fatalf("identify = %q, %t", id, ok)
	}
	for _, tc := range []struct {
		provider, model           string
		knownProvider, knownModel bool
	}{
		{"probe", "probe-upstream", true, true},
		{"probe", "probe-public", true, true},
		{"probe", " probe-public ", true, false},
		{"retired", "probe-public", false, false},
	} {
		if p, m := config.MatchModel(tc.provider, tc.model); p != tc.knownProvider || m != tc.knownModel {
			t.Errorf("MatchModel(%q, %q) = %t, %t", tc.provider, tc.model, p, m)
		}
	}
	if agent := config.DefaultAgent(); agent.Name != "custom" || len(agent.Tools) != 1 {
		t.Fatalf("agent = %+v", agent)
	}
	snapshot := config.Values()
	*snapshot.Providers[0].Models[0].ID = "changed"
	snapshot.Providers[0].ExtraBody[0] = '['
	snapshot.Agents[1].Tools[0] = "Bash"
	provider, ok := config.LookupProvider("probe")
	if !ok || provider.Protocol != "openai" || provider.Models[0].EffectiveID() != "probe-public" ||
		provider.extraBodyValues()["thinking"].(map[string]any)["enabled"] != true || config.DefaultAgent().Tools[0] != "Read" {
		t.Fatal("config snapshot shared mutable values or lost defaults")
	}
}

func TestBootFleetMemoryAndImageSettings(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML)
	defaults := Boot(path).Config.Values()
	if defaults.Memory.DreamIdleSeconds != nil || defaults.Memory.IndexHistory || defaults.Images.MaxEdge != 8000 ||
		!defaults.Fleet.Enabled || defaults.Fleet.RemotePort != 32523 || defaults.Fleet.ProbeIntervalSeconds != 60 ||
		defaults.Fleet.ConnectTimeoutSeconds != 5 || len(defaults.Fleet.Hosts) != 0 {
		t.Fatalf("unexpected settings defaults: memory=%+v images=%+v fleet=%+v", defaults.Memory, defaults.Images, defaults.Fleet)
	}
	writeFixture(t, path, validYAML+`memory: {dream_idle_seconds: 270, index_history: true}
images: {max_edge: 4096}
fleet:
  include: [dev]
  exclude: [offline]
  hosts:
    dev: {hostname: fixture, user: builder, port: 4321, api_key: test-only}
`)
	boot := Boot(path)
	if !boot.OK() {
		t.Fatalf("boot: %+v", boot.Problems)
	}
	values := boot.Config.Values()
	fleet, host := values.Fleet, values.Fleet.Hosts["dev"]
	if !values.Memory.IndexHistory || *values.Memory.DreamIdleSeconds != 270 || values.Images.MaxEdge != 4096 ||
		fleet.Include[0] != "dev" || fleet.Exclude[0] != "offline" ||
		*host.Hostname != "fixture" || *host.User != "builder" || *host.Port != 4321 || host.APIKey != "test-only" {
		t.Fatalf("unexpected effective settings: memory=%+v images=%+v fleet=%+v", values.Memory, values.Images, fleet)
	}
	*values.Memory.DreamIdleSeconds = 1
	fleet.Include[0], fleet.Exclude[0] = "changed", "changed"
	*host.Hostname, *host.User, *host.Port = "changed", "changed", 1
	delete(fleet.Hosts, "dev")
	again := boot.Config.Values()
	if *again.Memory.DreamIdleSeconds != 270 || again.Fleet.Include[0] != "dev" || again.Fleet.Exclude[0] != "offline" ||
		*again.Fleet.Hosts["dev"].Hostname != "fixture" || *again.Fleet.Hosts["dev"].User != "builder" || *again.Fleet.Hosts["dev"].Port != 4321 {
		t.Fatal("mutable fields escaped the effective settings snapshot")
	}
}

func TestBootProblemRetainsEndpoint(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, validYAML+"7: unknown\ngateway: {port: 1234}\n")
	boot := Boot(path)
	if boot.Reason != InvalidConfig || boot.Endpoint == nil || boot.Endpoint.Port != 1234 || !strings.Contains(boot.Detail, "顶层键必须是字符串") {
		t.Fatalf("non-string key boot = %+v", boot)
	}
	writeFixture(t, path, validYAML+"gateway: {host: '', port: 66000}\n")
	boot = Boot(path)
	if !boot.OK() || *boot.Endpoint != DefaultEndpoint() || boot.Config.Gateway().Port != 66000 {
		t.Fatalf("boot with overridden listener = %+v", boot)
	}
	writeFixture(t, path, "providers: [\n")
	boot = Boot(path)
	if boot.Reason != ParseError || boot.Endpoint != nil || !strings.Contains(boot.Detail, path) {
		t.Fatalf("malformed boot = %+v", boot)
	}
}

func TestConfigValidatesWindowsAndCoercion(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	writeFixture(t, path, strings.Replace(validYAML, "capabilities: {vision: true}", "context_window_tokens: '32000'", 1))
	boot := Boot(path)
	if len(boot.Problems) != 1 || *boot.Problems[0].Path != "providers[0].models[0].keep_recent_tokens" {
		t.Fatalf("window diagnostics = %+v", boot.Problems)
	}
}
