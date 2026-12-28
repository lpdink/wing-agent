package app

import (
	"encoding/json"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
)

func TestHTTPWireMemoryValidation(t *testing.T) {
	store := memory.New(filepath.Join(t.TempDir(), "memory.db"), nil)
	defer store.Close()
	server := httpWireMemoryServer(t, store)
	call := func(path string, body coverageFields, status int) httpapi.Error {
		t.Helper()
		method := "POST"
		if path == "/1" {
			method = "PATCH"
		}
		raw := httpWireCall(t, server, method, memoryPath+path, coverageJSON(t, body), status)
		var problem httpapi.Error
		if err := json.Unmarshal(raw, &problem); err != nil {
			t.Fatal(err)
		}
		return problem
	}
	// Each invalid sample has one offending field, including nested origin.
	for _, tc := range []struct {
		path, field string
		value       any
	}{
		{"", "summary", 1}, {"", "content", nil}, {"", "origin", nil}, {"", "source", "trace"},
		{"/list", "id", 3}, {"/list", "text", "note"}, {"/list", "limit", nil}, {"/list", "limit", "5"},
		{"/list", "limit", true}, {"/list", "limit", json.Number("5.0")}, {"/list", "offset", false},
		{"/list", "sources", "trace"}, {"/list", "sources", []int{1}}, {"/list", "workspace", nil},
		{"/search", "text", nil}, {"/search", "text", []string{}}, {"/1", "content", nil}, {"/1", "id", 3},
		{"", "origin.model_name", 1}, {"", "origin.workspace", nil}, {"", "origin.source", "trace"},
	} {
		body := coverageFields{}
		if tc.path == "" {
			body = coverageFields{"summary": "note", "content": "text"}
		}
		field := strings.TrimPrefix(tc.field, "origin.")
		if field != tc.field {
			origin := coverageFields{"session_id": httpWireActive, "model_name": "model-a"}
			origin[field] = tc.value
			body["origin"] = origin
		} else {
			body[field] = tc.value
		}
		if problem := call(tc.path, body, 422); problem.Code != "validation_error" || !strings.HasPrefix(problem.Detail, field+":") {
			t.Errorf("%v: %+v", body, problem)
		}
	}
	for _, tc := range []struct {
		path, field string
		body        coverageFields
	}{
		{"", "summary", coverageFields{"content": "text"}},
		{"", "content", coverageFields{"summary": "note"}},
		{"/search", "text", coverageFields{}},
		{"", "model_name", coverageFields{"summary": "note", "content": "text", "origin": coverageFields{"session_id": httpWireActive}}},
		{"", "session_id", coverageFields{"summary": "note", "content": "text", "origin": coverageFields{"model_name": "model-a"}}},
	} {
		if problem := call(tc.path, tc.body, 422); problem.Code != "validation_error" || problem.Detail != tc.field+": Field required" {
			t.Errorf("%v: %+v", tc.body, problem)
		}
	}
	// Well-typed business errors reach the service (400), unlike shape errors.
	for _, tc := range []struct {
		path string
		body coverageFields
	}{
		{"", coverageFields{"summary": "", "content": ""}},
		{"/list", coverageFields{"limit": 0}},
		{"/list", coverageFields{"sources": []string{"unknown"}}},
		{"/search", coverageFields{"text": "", "limit": memory.DefaultLimit + 100}},
		{"/1", coverageFields{}},
	} {
		if problem := call(tc.path, tc.body, 400); problem.Code != "bad_request" || problem.Detail == "" {
			t.Errorf("%v: %+v", tc.body, problem)
		}
	}
}

func TestHTTPWireMemoryRequestSchema(t *testing.T) {
	server := httpWireMemoryServer(t, &httpWireStore{t: t})
	raw := httpWireCall(t, server, "GET", "/openapi.json", nil, 200)
	var doc struct {
		Components struct {
			Schemas map[string]json.RawMessage `json:"schemas"`
		} `json:"components"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	seen := map[string]bool{}
	var check func(any)
	check = func(node any) {
		switch x := node.(type) {
		case map[string]any:
			for key, value := range x {
				if key == "default" || key == "nullable" && value == true || key == "type" && value == "null" {
					t.Fatalf("Memory fields require omission without defaults: %v", x)
				}
				if key == "$ref" {
					name := strings.TrimPrefix(value.(string), "#/components/schemas/")
					if !seen[name] {
						seen[name] = true
						var child any
						if err := json.Unmarshal(doc.Components.Schemas[name], &child); err != nil {
							t.Fatal(name, err)
						}
						check(child)
					}
				}
				check(value)
			}
		case []any:
			for _, value := range x {
				if value == "null" {
					t.Fatalf("nullable Memory field: %v", x)
				}
				check(value)
			}
		}
	}
	for name, want := range map[string][]string{
		"MemoryCreateRequest": {"content", "summary"}, "MemoryListRequest": {},
		"MemorySearchRequest": {"text"}, "MemoryUpdateRequest": {},
	} {
		var schema map[string]any
		if err := json.Unmarshal(doc.Components.Schemas[name], &schema); err != nil {
			t.Fatal(name, err)
		}
		var required []string
		fields, _ := schema["required"].([]any)
		for _, field := range fields {
			required = append(required, field.(string))
		}
		slices.Sort(required)
		if !slices.Equal(required, want) || schema["additionalProperties"] != false || schema["properties"] == nil {
			t.Fatalf("%s: %v", name, schema)
		}
		check(schema)
	}
}
