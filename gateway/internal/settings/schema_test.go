package settings

import (
	"bytes"
	"encoding/json"
	"slices"
	"testing"
)

func TestSchemaGroupsAndDeclarationInvariants(t *testing.T) {
	schema := DescribeSchema("example", "/isolated/core/config.yaml")
	groupIDs := []string{"providers", "agents", "behavior", "images", "files", "sessions", "memory", "gateway", "fleet", "advanced"}
	if schema.Root.Path != "config" || len(schema.Groups) != len(groupIDs) {
		t.Fatalf("schema root or group count is wrong: %+v", schema.Groups)
	}
	var grouped []string
	for index, group := range schema.Groups {
		if group.ID != groupIDs[index] {
			t.Fatalf("group %d = %s, want %s", index, group.ID, groupIDs[index])
		}
		for position, key := range group.Members {
			field := schema.Root.child(key)
			if field == nil || field.Section == nil || *field.Section != group.Title {
				t.Fatalf("group %s field %q missing section", group.ID, key)
			}
			if position == 0 && (field.SectionDoc == nil || *field.SectionDoc != group.Doc) || position != 0 && field.SectionDoc != nil {
				t.Fatalf("group %s field %q has wrong section documentation", group.ID, key)
			}
			grouped = append(grouped, key)
		}
	}
	var children, boundedLists []string
	for _, child := range schema.Root.Children {
		children = append(children, child.Key)
	}
	if !slices.Equal(grouped, children) {
		t.Fatalf("group sequence differs from declaration sequence: %v, %v", grouped, children)
	}
	var visit func(*SettingNode)
	visit = func(node *SettingNode) {
		if node.Kind == "list" && node.Element == nil {
			t.Fatalf("missing list element at %q", node.Path)
		}
		if node.Element != nil {
			if node.Element.Path != node.Path+"[]" || node.Element.Key != "[]" {
				t.Fatalf("invalid element shape at %q", node.Path)
			}
			if node.MinItems != nil {
				if *node.MinItems != 1 {
					t.Fatalf("unexpected lower list bound at %q", node.Path)
				}
				boundedLists = append(boundedLists, node.Path)
			}
			visit(node.Element)
		}
		if node.Secret != (node.Kind == "secret") || node.limitedChoices && (node.Kind != "enum" || len(node.Choices) < 2) {
			t.Fatalf("invalid editing or validation metadata at %q", node.Path)
		}
		for _, child := range node.Children {
			path := node.Path
			if node == schema.Root {
				path = ""
			}
			if child.Path != childPath(path, child.Key) {
				t.Fatalf("invalid path %q under %q", child.Path, path)
			}
			visit(child)
		}
	}
	visit(schema.Root)
	if !slices.Equal(boundedLists, []string{"providers", "providers[].models", "agents"}) {
		t.Fatalf("lower list bounds drifted: %v", boundedLists)
	}
	data, err := json.Marshal(schema)
	if err != nil || bytes.Contains(data, []byte(`"identity_field"`)) || bytes.Contains(data, []byte(`"limited_choices"`)) ||
		bytes.Contains(data, []byte(`"strict"`)) {
		t.Fatalf("schema contains runtime metadata: %v", err)
	}
}
