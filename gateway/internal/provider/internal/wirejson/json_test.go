package wirejson_test

import (
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider/internal/wirejson"
)

func TestWireAndCanonicalNumberFormatting(t *testing.T) {
	raw := []byte(`{"c":1e-10000000000,"z":1e10000000000,"a":-0,"b":-1.234567890123456789,"d":1e-5,"a":2}`)
	wire, err := wirejson.ToolArguments(raw)
	if err != nil || wire != `{"c": 1e-10000000000, "z": 1e10000000000, "a": 2, "b": -1.234567890123456789, "d": 1e-05}` {
		t.Fatalf("tool arguments %s error=%v", wire, err)
	}
	canonical, err := wirejson.Canonical([]byte(`{"c":1e-10000000000,"z":-0,"b":-1.234567890123456789,"d":1e-5}`))
	if err != nil || canonical != `{"b":-1.2345678901234567,"c":0.0,"d":1e-05,"z":0}` {
		t.Fatalf("canonical %s error=%v", canonical, err)
	}
}

func TestJSONStringsAndInvalidInput(t *testing.T) {
	var out strings.Builder
	wirejson.AppendString(&out, "\x01\b\f\n\r\t\\\"中\ufffd\xff\u2028")
	if out.String() != `"\u0001\b\f\n\r\t\\\"中��`+"\u2028\"" {
		t.Errorf("quoted string %q", out.String())
	}
	for _, invalid := range []string{"", "{} {}", `{"z":`, `{"z":[1,}`, `{"z":[1}`} {
		if _, err := wirejson.Canonical([]byte(invalid)); err == nil {
			t.Errorf("accepted %q as JSON", invalid)
		}
	}
}
