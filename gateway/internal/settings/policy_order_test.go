package settings

import (
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"
)

func TestPolicyYAMLPermissionMustBeExact(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	for _, text := range []string{
		"0:01.00000000000000001", "!!float 0:01.00000000000000001", "!!float '0:00.99999999999999999'",
		"!!float 0x1.0000000000000001p+0", "!!float 1.00000000000000001", "!!float 1e-500", "!!float 1:bad",
	} {
		writeFixture(t, path, validYAML+"yolo: "+text+"\n")
		if boot := Boot(path); boot.OK() {
			t.Errorf("accepted yolo %s as %v", text, boot.Config.Yolo())
		}
	}
	for text, want := range map[string]bool{
		"0:01.0": true, "!!float '0:01.00'": true, "!!float 1e+0": true,
		"!!float .1e+1": true, "!!float '-0:00.00'": false, "0:00.0": false,
	} {
		writeFixture(t, path, validYAML+"yolo: "+text+"\n")
		if boot := Boot(path); !boot.OK() || boot.Config.Yolo() != want {
			t.Errorf("valid yolo %s: %+v", text, boot)
		}
	}
}

func TestPolicyExtraBodyFromYAML(t *testing.T) {
	const params = `[1.0e-500,1.0e+500,0.12345678901234567891,0.12345678901234567892]`
	path := filepath.Join(t.TempDir(), "config.yaml")
	for number, want := range map[string]bool{"1.0e-500": true, "1.0e+500": true, "-0.0e+500": false} {
		text := strings.Replace(validYAML, "{thinking: {enabled: on, rate: 1.0}}", "{enable_thinking: "+number+", schema: {z: "+params+", a: 1}}", 1)
		writeFixture(t, path, text)
		boot := Boot(path)
		if !boot.OK() {
			t.Fatal(boot.Problems)
		}
		provider := boot.Config.Values().Providers[0]
		if provider.ConfiguredThinking() != want {
			t.Errorf("thinking for %s: got %v", number, !want)
		}
		doc := readSettings(t, path)
		for _, value := range []any{doc, provider} {
			encoded, err := json.Marshal(value)
			if err != nil || !strings.Contains(string(encoded), `"schema":{"z":`+params+`,"a":1}`) {
				t.Errorf("lost order/precision in %T: %s, %v", value, encoded, err)
			}
		}
	}
}

func TestPolicyJSONEditKeepsPrecisionOrderAndAliases(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	original := strings.Replace(validYAML, "{thinking: {enabled: on, rate: 1.0}}", `{schema: &seq [{z: 1, a: 2}], copy: *seq, "new": 1.0}`, 1) + "future: *seq\n"
	writeFixture(t, path, original)
	doc := readSettings(t, path)
	raw, err := json.Marshal(doc.Values)
	if err != nil {
		t.Fatal(err)
	}
	const exact = `0.12345678901234567892`
	edited := strings.Replace(string(raw), `"schema":[{"z":1,"a":2}]`, `"schema":[{"a":2,"z":1}]`, 1)
	edited = strings.Replace(edited, `"new":1.0`, `"new":{"z":123,"quoted\"key":[null,{},[],1.0e-500],"\u007a":`+exact+`}`, 1)
	values, err := DecodeEditor([]byte(edited))
	if err != nil {
		t.Fatal(err)
	}
	result, err := NewStore(path).Save(values, &doc.Fingerprint)
	if err != nil || !result.OK || len(result.Changed) != 1 || result.Changed[0] != "providers[0].extra_body" {
		t.Fatalf("save: %+v %v", result, err)
	}
	const want = `{"schema":[{"a":2,"z":1}],"copy":[{"z":1,"a":2}],"new":{"z":` + exact + `,"quoted\"key":[null,{},[],1.0e-500]}}`
	for _, cfg := range []*Config{result.Config, Boot(path).Config} {
		provider := cfg.Values().Providers[0]
		if provider.APIKey != "probe-test-key" || string(provider.ExtraBody) != want {
			t.Fatalf("provider options: %s", provider.ExtraBody)
		}
	}
	if text := readFixture(t, path); !strings.Contains(text, "copy: &id001") || !strings.Contains(text, "future: *id001") {
		t.Fatal("unmodified alias lost")
	}
	for _, raw := range []string{`[]`, `null`, `{"providers":[`, `{"x":"\ud800"}`} {
		if _, err := DecodeEditor([]byte(raw)); err == nil {
			t.Errorf("accepted %s", raw)
		}
	}
}
