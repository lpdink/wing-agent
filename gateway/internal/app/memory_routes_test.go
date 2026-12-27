package app

import (
	"fmt"
	"reflect"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestMemoryRoutesKeepProvenanceAndCountOnlyReturnedDocuments(t *testing.T) {
	h := startCoverageGateway(t, "http://127.0.0.1:1", provider.OpenAI, nil)
	const root = "/api/memory"
	note := coverageFields{"summary": "release policy", "content": "--original-flag"}
	h.json(t, "POST", root, []coverageFields{note}, "", 422)
	note["origin"] = coverageFields{"session_id": "author"}
	h.json(t, "POST", root, note, "", 422)
	note["origin"] = coverageFields{"session_id": "author", "model_name": "fixture"}
	h.json(t, "POST", root, coverageFields{"summary": " ", "content": note["content"]}, "", 400)
	saved := h.json(t, "POST", root, note, "", 201)
	if saved["session_id"] != "author" || saved["model_name"] != "fixture" || saved["source"] != "explicit" || saved["ts"] == nil {
		t.Fatal(saved)
	}
	path := fmt.Sprintf("%s/%.0f", root, saved["id"])
	patch := coverageFields{"content": "--revised-flag"}
	h.json(t, "PATCH", path, coverageFields{"summary": "discard", "content": " "}, "", 400)
	h.json(t, "PATCH", path, coverageFields{"content": "discard", "origin": note["origin"]}, "", 422)
	h.json(t, "GET", root+"/9223372036854775808", nil, "", 400)
	h.json(t, "PATCH", path+".0", patch, "", 422)
	h.json(t, "DELETE", path+".0", nil, "", 422)
	if got := h.json(t, "GET", path, nil, "", 200); got["summary"] != note["summary"] || got["content"] != note["content"] || got["updated_at"] != nil {
		t.Fatalf("rejected write changed note: %v", got)
	}
	updated := h.json(t, "PATCH", path, patch, "", 200)
	for k, v := range saved {
		if updated[k] != v {
			t.Fatalf("edit changed %s: %v -> %v", k, saved, updated)
		}
	}
	if updated["updated_at"] == nil {
		t.Fatal(updated)
	}
	updated["summary"] = note["summary"]
	page := func(route string, query coverageFields) []any {
		t.Helper()
		return h.json(t, "POST", root+route, query, "", 200)["items"].([]any)
	}
	query := coverageFields{"text": patch["content"]}
	h.json(t, "POST", root+"/list", query, "", 422)
	h.json(t, "POST", root+"/search", coverageFields{}, "", 422)
	h.json(t, "POST", root+"/search", coverageFields{"text": " "}, "", 400)
	if old := page("/search", coverageFields{"text": note["content"]}); len(old) != 0 {
		t.Fatal(old)
	}
	if got := page("/search", query); !reflect.DeepEqual(got, []any{updated}) {
		t.Fatalf("search returned stale or unredacted content: %v", got)
	}
	if got := h.json(t, "DELETE", path, nil, "", 200); got["id"] != saved["id"] {
		t.Fatal(got)
	}
	h.json(t, "DELETE", path, nil, "", 404)
	h.json(t, "GET", path, nil, "", 404)
	if rows := page("/list", coverageFields{}); len(rows) != 0 {
		t.Fatalf("deleted or rejected notes visible: %v", rows)
	}
	scrape := string(h.request(t, "GET", "/metrics", nil, "", "", 200))
	for _, kind := range []string{"reads", "hits"} {
		sample := `wing_memory_` + kind + `_total{source="explicit"} 1` + "\n"
		if !strings.Contains(scrape, sample) {
			t.Errorf("expected %s", sample)
		}
	}
}
