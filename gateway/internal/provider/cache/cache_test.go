package cache_test

import (
	"encoding/json"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
)

func TestCanonicalObjectsAndLabels(t *testing.T) {
	segment, err := cache.Object(cache.ToolLabel("Read"), json.RawMessage(`{"z":9007199254740993.0,"a":"中<&>\u2028","c":1e-5}`))
	if err != nil {
		t.Fatal(err)
	}
	if segment.SHA != "2be3d4b64595f2ee" || segment.Chars != 45 {
		t.Fatalf("segment %+v", segment)
	}
	if cache.HistoryLabel("", "user") != "history:-:user" || cache.RuleLabel("p") != "rules:p" || cache.SkillLabel("s") != "skills:s" {
		t.Fatal("unexpected cache labels")
	}
	if _, err := cache.Object("bad", json.RawMessage(`{`)); err == nil {
		t.Fatal("invalid JSON has no cache segment")
	}
}

func TestOrderedPrefixFingerprint(t *testing.T) {
	base := cache.Text(cache.SystemBase, "基\n🙂", nil)
	tool, err := cache.Object(cache.ToolLabel("Read"), json.RawMessage(`{"required":["path"],"strict":true,"default":null}`))
	if err != nil || base.Chars != 3 || tool.Chars != 50 {
		t.Fatalf("prefix cost: %+v %+v (%v)", base, tool, err)
	}
	const expected = "e00f0a3993f9064e"
	if got := cache.Fingerprint([]cache.Segment{base, tool}); got != expected {
		t.Fatalf("prefix fingerprint %s, want %s", got, expected)
	}
	if cache.Fingerprint([]cache.Segment{tool, base}) == expected {
		t.Fatal("reordered provider prefix retained its cache identity")
	}
}

func TestFingerprintFramesArbitraryLabels(t *testing.T) {
	// The former delimiter stream for both prefixes was rules:a:1|rules:b:2|rules:c:3.
	left := []cache.Segment{{Label: "rules:a", SHA: "1"}, {Label: "rules:b:2|rules:c", SHA: "3"}}
	right := []cache.Segment{{Label: "rules:a:1|rules:b", SHA: "2"}, {Label: "rules:c", SHA: "3"}}
	if cache.Fingerprint(left) == cache.Fingerprint(right) {
		t.Fatal("segment boundaries were lost")
	}
}

func TestObjectIdentityRetainsNumberTokensAndOrder(t *testing.T) {
	seen := map[string]string{}
	for _, raw := range []string{
		`{"x":1}`, `{"x":1.0}`, `{"x":"1"}`, `{"x":true}`,
		`{"x":1e-500}`, `{"x":0.0}`, `{"x":1e500}`, `{"x":1e501}`,
		`{"x":[{"a":1.234567890123456789}]}`, `{"x":[{"a":1.234567890123456788}]}`,
		`{"x":9007199254740992.0}`, `{"x":9007199254740993.0}`,
		`{"x":1,"z":2}`, `{"z":2,"x":1}`,
	} {
		segment, err := cache.Object("tools:Read", json.RawMessage(raw))
		if err != nil {
			t.Fatal(err)
		}
		if other, found := seen[segment.SHA]; found {
			t.Fatalf("%s and %s share %s", raw, other, segment.SHA)
		}
		seen[segment.SHA] = raw
	}
}
