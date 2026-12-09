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
