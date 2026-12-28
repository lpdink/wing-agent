package wirejson_test

import (
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
)

func TestPromptNumbersAndDuplicateNames(t *testing.T) {
	raw := []byte(`{"c":1e-10000000000,"z":1e10000000000,"a":-0,"b":-1.234567890123456789,"d":1e-5,"a":2}`)
	wire, err := wirejson.Prompt(raw)
	if err != nil || wire != `{"c": 1e-10000000000, "z": 1e10000000000, "a": 2, "b": -1.234567890123456789, "d": 1e-05}` {
		t.Fatalf("tool arguments %s error=%v", wire, err)
	}
	payload := `{"z":[1.0,1e2,-0.0,0.0001,0.00001,1e16,1.20e-3,1e400,1e-500,` + strings.Repeat("9", 500) + `],"b":[{"k":{"old":1},"name":"中\ud83d\ude00\u2028<&>","\u006b":{"new":true}}]}`
	got, err := wirejson.Prompt([]byte(payload))
	want := `{"z": [1.0, 100.0, -0.0, 0.0001, 1e-05, 1e+16, 0.0012, 1e400, 1e-500, ` + strings.Repeat("9", 500) + `], "b": [{"k": {"new": true}, "name": "中😀` + "\u2028" + `<&>"}]}`
	if err != nil || got != want {
		t.Fatalf("prompt %q err=%v, want %q", got, err, want)
	}
}

func TestInvalidObjects(t *testing.T) {
	for _, invalid := range []string{"", "{} {}", `{"z":`, `{"z":[1,}`, `{"z":[1`, `[]`, `{"x":NaN}`, `{"x":-Infinity}`, `{"bad":"\udfff"}`, "{\"x\":\"\xff\"}"} {
		if _, err := wirejson.Prompt([]byte(invalid)); err == nil {
			t.Errorf("accepted %q as JSON", invalid)
		}
	}
}
