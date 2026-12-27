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
	if segment.SHA != "b8109c4164bee15d" || segment.Chars != 46 {
		t.Fatalf("segment %+v", segment)
	}
	if cache.HistoryLabel("", "user") != "history:-:user" || cache.RuleLabel("p") != "rules:p" || cache.SkillLabel("s") != "skills:s" {
		t.Fatal("unexpected cache labels")
	}
	if _, err := cache.Object("bad", json.RawMessage(`{`)); err == nil {
		t.Fatal("invalid JSON has no cache segment")
	}
}

func TestOrderedPrefixMatchesPythonCacheLedger(t *testing.T) {
	// uv run python -c 'import wing.schema.cache as c; a = c.CachePart.text(c.SYSTEM_BASE, "基\n🙂")
	// b = c.CachePart.obj(c.tools_label("Read"), dict(required=["path"], strict=True, default=None))
	// print(a.chars, b.chars, c.fingerprint([a, b]))'
	base := cache.Text(cache.SystemBase, "基\n🙂", nil)
	tool, err := cache.Object(cache.ToolLabel("Read"), json.RawMessage(`{"required":["path"],"strict":true,"default":null}`))
	if err != nil || base.Chars != 3 || tool.Chars != 50 {
		t.Fatalf("prefix cost: %+v %+v (%v)", base, tool, err)
	}
	const expected = "71b44196340f4f52"
	if got := cache.Fingerprint([]cache.Segment{base, tool}); got != expected {
		t.Fatalf("prefix fingerprint %s, want %s", got, expected)
	}
	if cache.Fingerprint([]cache.Segment{tool, base}) == expected {
		t.Fatal("reordered provider prefix retained its cache identity")
	}
}
