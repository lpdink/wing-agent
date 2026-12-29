package httpapi_test

import (
	"encoding/json"
	"fmt"
	"math"
	"net/url"
	"os"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

const schemaPrefix = "#/components/schemas/"

type document struct {
	OpenAPI    string
	Paths      map[string]map[string]operation
	Components struct{ Schemas models }
}

type operation struct {
	OperationID string
	Parameters  []struct {
		In, Name string
		Required bool
		Schema   *schema
	}
	RequestBody *content
	Responses   map[string]content
}

type content struct {
	Required bool
	Content  map[string]struct{ Schema *schema }
	Headers  map[string]struct{ Schema *schema }
}

type models map[string]*schema

// This is the JSON Schema subset used by the gateway. Test samples are stricter
// than client input: unexpected keys also fail on open DTOs, so a renamed JSON
// field cannot be swallowed as an extension. Explicit maps stay open.
type schema struct {
	Ref                                string `json:"$ref"`
	Type, Format, Pattern              string
	Required                           []string
	Properties                         models
	AdditionalProperties               json.RawMessage
	MinProperties                      int
	Items                              *schema
	AnyOf                              []*schema
	Enum                               []any
	Const                              any
	Minimum, Maximum, ExclusiveMinimum *float64
	MaxLength, MaxItems                *int
}

func (m models) validate(s *schema, value any) error {
	if s == nil {
		return fmt.Errorf("missing schema")
	}
	for depth := 0; s.Ref != ""; depth++ {
		name, local := strings.CutPrefix(s.Ref, schemaPrefix)
		if !local || m[name] == nil || depth >= len(m) {
			return fmt.Errorf("unresolved %s", s.Ref)
		}
		s = m[name]
	}
	if len(s.AnyOf) > 0 {
		var reasons []string
		for _, choice := range s.AnyOf {
			err := m.validate(choice, value)
			if err == nil {
				return nil
			}
			reasons = append(reasons, err.Error())
		}
		return fmt.Errorf("no matching alternative (%s)", strings.Join(reasons, ", "))
	}
	if s.Const != nil && !reflect.DeepEqual(value, s.Const) {
		return fmt.Errorf("want constant %v", s.Const)
	}
	if len(s.Enum) > 0 && !slices.ContainsFunc(s.Enum, func(item any) bool { return reflect.DeepEqual(item, value) }) {
		return fmt.Errorf("not in %v", s.Enum)
	}
	switch v := value.(type) {
	case nil:
		if s.Type == "null" {
			return nil
		}
	case bool:
		if s.Type == "boolean" {
			return nil
		}
	case string:
		if s.Type == "string" {
			if s.Format == "date-time" {
				if _, err := time.Parse(time.RFC3339Nano, v); err != nil {
					return err
				}
			}
			if s.MaxLength != nil && utf8.RuneCountInString(v) > *s.MaxLength {
				return fmt.Errorf("string exceeds maxLength")
			}
			if s.Pattern != "" && !regexp.MustCompile(s.Pattern).MatchString(v) {
				return fmt.Errorf("does not match %s", s.Pattern)
			}
			return nil
		}
	case float64:
		if s.Type == "number" || s.Type == "integer" && math.Trunc(v) == v {
			if s.Minimum != nil && v < *s.Minimum || s.Maximum != nil && v > *s.Maximum || s.ExclusiveMinimum != nil && v <= *s.ExclusiveMinimum {
				return fmt.Errorf("%v out of bounds", v)
			}
			return nil
		}
	case []any:
		if s.Type == "array" {
			if s.MaxItems != nil && len(v) > *s.MaxItems {
				return fmt.Errorf("array exceeds maxItems")
			}
			for i, elem := range v {
				if err := m.validate(s.Items, elem); err != nil {
					return fmt.Errorf("[%d]: %w", i, err)
				}
			}
			return nil
		}
	case map[string]any:
		if s.Type == "object" {
			if len(v) < s.MinProperties {
				return fmt.Errorf("want at least %d properties", s.MinProperties)
			}
			for _, key := range s.Required {
				if _, ok := v[key]; !ok {
					return fmt.Errorf("missing %s", key)
				}
			}
			for key, elem := range v {
				child := s.Properties[key]
				if child == nil {
					switch string(s.AdditionalProperties) {
					case "true":
						continue
					case "", "false":
						return fmt.Errorf("undocumented field %s", key)
					default:
						if err := json.Unmarshal(s.AdditionalProperties, &child); err != nil {
							return err
						}
					}
				}
				// Settings and tools accept arbitrary JSON defaults.
				if key == "default" && child.Type == "" && child.Ref == "" && child.AnyOf == nil {
					continue
				}
				if err := m.validate(child, elem); err != nil {
					return fmt.Errorf("%s: %w", key, err)
				}
			}
			return nil
		}
	}
	return fmt.Errorf("got %T, want %q", value, s.Type)
}

func checkDocument(t *testing.T, doc document) {
	t.Helper()
	if doc.OpenAPI != "3.1.0" {
		t.Fatalf("unexpected OpenAPI version %q", doc.OpenAPI)
	}
	// buildOpenAPI filters optional routes on partial servers. With all services
	// installed, no source operation should disappear during that filtering.
	data, err := os.ReadFile("openapi.json")
	if err != nil {
		t.Fatal(err)
	}
	var source document
	if err := json.Unmarshal(data, &source); err != nil {
		t.Fatal(err)
	}
	for path, methods := range source.Paths {
		if len(methods) == 0 {
			t.Errorf("empty path %s", path)
		}
		for method := range methods {
			if _, ok := doc.Paths[path][method]; !ok {
				t.Errorf("no registered route for %s %s", method, path)
			}
		}
	}
	checkModels(t, doc.Components.Schemas)
	checkRemoteReply(t, doc.Components.Schemas)
	ids := map[string]string{}
	for path, methods := range doc.Paths {
		for method, op := range methods {
			key := method + " " + path
			if op.OperationID == "" || ids[op.OperationID] != "" {
				t.Errorf("%s: invalid operationId %q (also %s)", key, op.OperationID, ids[op.OperationID])
			}
			ids[op.OperationID] = key
			for status, body := range op.Responses {
				if strings.HasPrefix(status, "2") || method == "head" {
					continue
				}
				if s := body.Content[jsonMedia].Schema; s == nil || s.Ref != schemaPrefix+"ErrorResponse" {
					t.Errorf("%s %s: want ErrorResponse", key, status)
				}
			}
		}
	}
}

// Inspect references even in branches without a populated example (for
// example tool calls inside a history row). Named recursive schemas such as
// SettingNodeProto are checked once, never expanded here.
func checkModels(t *testing.T, m models) {
	t.Helper()
	var check func(string, *schema)
	check = func(path string, s *schema) {
		if s == nil {
			t.Fatalf("missing schema for %s", path)
		}
		switch {
		case s.Ref != "":
			name, local := strings.CutPrefix(s.Ref, schemaPrefix)
			if !local || m[name] == nil {
				t.Fatalf("%s: unresolved %s", path, s.Ref)
			}
		case len(s.AnyOf) > 0:
			for _, choice := range s.AnyOf {
				check(path, choice)
			}
		case s.Type == "object":
			for _, key := range s.Required {
				if s.Properties[key] == nil {
					t.Errorf("%s requires undefined field %s", path, key)
				}
			}
			for key, child := range s.Properties {
				check(path+"."+key, child)
			}
			switch string(s.AdditionalProperties) {
			case "", "false":
				if len(s.Properties) == 0 {
					t.Errorf("%s: empty object schema", path)
				}
			case "true":
			default:
				var elem schema
				if err := json.Unmarshal(s.AdditionalProperties, &elem); err != nil {
					t.Fatal(err)
				}
				check(path+".*", &elem)
			}
		case s.Type == "array":
			check(path+"[]", s.Items)
		case s.Type == "":
			if path != "SettingNodeProto.default" && path != "ToolParam.default" {
				t.Errorf("%s: missing type or reference", path)
			}
		case !slices.Contains([]string{"integer", "number", "boolean", "string", "null"}, s.Type):
			t.Errorf("%s: unknown type %s", path, s.Type)
		}
	}
	for name, s := range m {
		check(name, s)
	}
	for _, name := range []string{"MemoryCreateRequest", "MemoryUpdateRequest", "MemoryListRequest", "MemorySearchRequest", "_OriginInput"} {
		if s := m[name]; s == nil || string(s.AdditionalProperties) != "false" {
			t.Errorf("%s must reject extra keys", name)
		}
	}
}

func checkParameters(t *testing.T, op operation, method, target string) {
	t.Helper()
	u, err := url.Parse(target)
	if err != nil {
		t.Fatal(err)
	}
	query := u.Query()
	header := needsClient(target)
	memoryID := strings.HasPrefix(u.Path, "/api/memory/") && method != "POST"
	for _, p := range op.Parameters {
		var v any
		var required bool
		switch p.In {
		case "path":
			if !memoryID || p.Name != "id" {
				t.Fatalf("%s unexpected path parameter %s", target, p.Name)
			}
			memoryID = false
			required = true
			v, err = strconv.ParseFloat(strings.TrimPrefix(target, "/api/memory/"), 64)
		case "header":
			if !header || p.Name != "x-client-id" {
				t.Fatalf("%s unexpected header %s", target, p.Name)
			}
			header = false
			required = true
			v = "contract"
		case "query":
			required = p.Name == "path" || p.Name == "media_id" || p.Name == "session_id" && u.Path != "/api/usage"
			v = query.Get(p.Name)
			if !query.Has(p.Name) {
				t.Fatalf("%s missing parameter example %s", target, p.Name)
			}
			switch p.Name {
			case "offset", "limit":
				v, err = strconv.ParseFloat(query.Get(p.Name), 64)
			case "tree", "all":
				v, err = strconv.ParseBool(query.Get(p.Name))
			}
			query.Del(p.Name)
		default:
			t.Fatalf("%s unknown parameter location %s", target, p.In)
		}
		if err != nil || p.Required != required {
			t.Fatalf("%s invalid parameter %s (required=%v, err=%v)", target, p.Name, p.Required, err)
		}
		if err := (models{}).validate(p.Schema, v); err != nil {
			t.Fatalf("%s %s: %v", target, p.Name, err)
		}
	}
	if len(query) > 0 || header || memoryID {
		t.Fatalf("%s undocumented parameters: query=%v header=%v id=%v", target, query, header, memoryID)
	}
}

func checkRemoteReply(t *testing.T, schemas models) {
	t.Helper()
	data, err := os.ReadFile("testdata/ws_wire_cli/wire_remote_media.jsonl")
	if err != nil {
		t.Fatal(err)
	}
	var frame, history map[string]any
	lines := strings.Split(strings.TrimSpace(string(data)), "\n")
	if len(lines) != 4 || json.Unmarshal([]byte(lines[1]), &frame) != nil || json.Unmarshal([]byte(lines[3]), &history) != nil {
		t.Fatal("invalid remote media fixture")
	}
	result := schemas["RemoteToolCallResult"]
	if err := schemas.validate(result, frame); err != nil {
		t.Fatalf("tool reply: %v", err)
	}
	if err := schemas.validate(schemas["HistoryMessage"], history); err != nil {
		t.Fatalf("history: %v", err)
	}
	item := frame["media"].([]any)[0]
	for _, invalid := range []any{nil, history["media"], []any{item, item, item, item, item, item, item, item, item}} {
		frame["media"] = invalid
		if err := schemas.validate(result, frame); err == nil {
			t.Fatalf("invalid host media: %v", invalid)
		}
	}
	delete(frame, "media")
	if err := schemas.validate(result, frame); err != nil {
		t.Fatalf("plain text reply: %v", err)
	}
}
