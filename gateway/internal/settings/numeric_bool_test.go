package settings

import (
	"encoding/json"
	"math"
	"path/filepath"
	"strings"
	"testing"
)

func TestBootNumericBooleans(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	const vision = "vision: true"
	if n := strings.Count(validYAML, vision); n != 1 {
		t.Fatalf("expected one %q in validYAML, found %d", vision, n)
	}
	text := strings.Replace(validYAML, vision, "vision: 1", 1)
	writeFixture(t, path, text+"fleet: {enabled: 0}\n")
	boot := Boot(path)
	if !boot.OK() {
		t.Fatalf("numeric booleans rejected: %+v", boot.Problems)
	}
	values := boot.Config.Values()
	if !values.Providers[0].Models[0].Capabilities.Vision || values.Fleet.Enabled {
		t.Fatal("expected vision enabled and fleet disabled")
	}
}

func TestNumericBooleanBoundaries(t *testing.T) {
	for _, test := range []struct {
		raw  any
		want bool
	}{
		{json.Number("0"), false}, {json.Number("1"), true},
		{0.0, false}, {1.0, true},
		{"Off", false}, {"YES", true},
	} {
		if got, ok := asBool(test.raw); !ok || got != test.want {
			t.Errorf("asBool(%T %v) = (%t, %t), want (%t, true)", test.raw, test.raw, got, ok, test.want)
		}
	}
	for _, raw := range []any{
		nil, -1, 2, "1.0", " 0", json.Number("1e400"), math.NaN(), math.Inf(1),
		math.SmallestNonzeroFloat64, math.Nextafter(1, 0), math.Nextafter(1, 2),
	} {
		if got, ok := asBool(raw); ok {
			t.Errorf("asBool(%T %v) accepted as %t", raw, raw, got)
		}
	}
}
