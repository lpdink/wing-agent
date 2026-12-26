package settings

import (
	"bytes"
	_ "embed"
	"encoding/json"
	"fmt"
)

// declarations contains the ordered settings fields, defaults, and presentation metadata.
//
//go:embed declarations.json
var declarations []byte

var catalog = loadSchema().Root

// Schema describes the settings editor and the configuration file it edits.
type Schema struct {
	Version    string         `json:"version"`
	ConfigPath string         `json:"config_path"`
	Root       *SettingNode   `json:"root"`
	Groups     []SettingGroup `json:"groups"`
}

type SettingGroup struct {
	ID      string   `json:"id"`
	Title   string   `json:"title"`
	Doc     string   `json:"doc"`
	Members []string `json:"members"`
}

type SettingChoice struct {
	Value string  `json:"value"`
	Doc   *string `json:"doc"`
}

type SettingNode struct {
	Key            string          `json:"key"`
	Path           string          `json:"path"`
	Title          string          `json:"title"`
	Doc            string          `json:"doc"`
	Notes          []string        `json:"notes"`
	Example        *string         `json:"example"`
	Order          int             `json:"order"`
	Kind           string          `json:"kind"`
	Required       bool            `json:"required"`
	Nullable       bool            `json:"nullable"`
	Default        any             `json:"default"`
	HasDefault     bool            `json:"has_default"`
	Min            *float64        `json:"min"`
	Max            *float64        `json:"max"`
	ExclusiveMin   bool            `json:"exclusive_min"`
	ExclusiveMax   bool            `json:"exclusive_max"`
	MinLength      *int            `json:"min_length"`
	Pattern        *string         `json:"pattern"`
	Choices        []SettingChoice `json:"choices"`
	MinItems       *int            `json:"min_items"`
	MaxItems       *int            `json:"max_items"`
	Secret         bool            `json:"secret"`
	Apply          string          `json:"apply"`
	Editable       bool            `json:"editable"`
	Deprecated     *string         `json:"deprecated"`
	Section        *string         `json:"section"`
	SectionDoc     *string         `json:"section_doc"`
	SummaryFields  []string        `json:"summary_fields"`
	ValueHint      *string         `json:"value_hint"`
	Children       []*SettingNode  `json:"children"`
	Element        *SettingNode    `json:"element"`
	Variants       []*SettingNode  `json:"variants"`
	identityField  string
	limitedChoices bool
	strict         bool
}

func (n *SettingNode) UnmarshalJSON(data []byte) error {
	type fields SettingNode
	*n = SettingNode{
		Notes: []string{}, Choices: []SettingChoice{}, SummaryFields: []string{},
		Children: []*SettingNode{}, Editable: true,
	}
	raw := struct {
		*fields
		IdentityField  string `json:"identity_field"`
		LimitedChoices bool   `json:"limited_choices"`
		Strict         bool   `json:"strict"`
	}{fields: (*fields)(n)}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	if err := decoder.Decode(&raw); err != nil {
		return err
	}
	n.identityField = raw.IdentityField
	n.limitedChoices = raw.LimitedChoices
	n.strict = raw.Strict
	return nil
}

func loadSchema() Schema {
	var schema Schema
	if err := json.Unmarshal(declarations, &schema); err != nil {
		panic(err)
	}
	if err := schema.applyGroups(); err != nil {
		panic(err)
	}
	return schema
}

func (s *Schema) applyGroups() error {
	if s.Root == nil || s.Root.Kind != "object" {
		return fmt.Errorf("settings declarations require an object root")
	}
	groupsByField := make(map[string]*SettingGroup)
	groupIDs := make(map[string]bool)
	for index := range s.Groups {
		group := &s.Groups[index]
		if group.ID == "" || group.Title == "" || group.Doc == "" || len(group.Members) == 0 || groupIDs[group.ID] {
			return fmt.Errorf("invalid settings group %q", group.ID)
		}
		groupIDs[group.ID] = true
		for _, member := range group.Members {
			if _, exists := groupsByField[member]; exists {
				return fmt.Errorf("field %q occurs in more than one settings group entry", member)
			}
			groupsByField[member] = group
		}
	}
	var previous *SettingGroup
	visited := make(map[string]bool)
	for _, child := range s.Root.Children {
		group, ok := groupsByField[child.Key]
		if !ok {
			return fmt.Errorf("field %q has no settings group or occurs twice", child.Key)
		}
		delete(groupsByField, child.Key)
		child.Section = &group.Title
		if group != previous {
			if visited[group.ID] {
				return fmt.Errorf("settings group %q has noncontiguous members", group.ID)
			}
			child.SectionDoc = &group.Doc
			visited[group.ID] = true
			previous = group
		}
	}
	if len(groupsByField) != 0 {
		return fmt.Errorf("settings groups mention undeclared fields")
	}
	return nil
}

// DescribeSchema returns a separately owned copy of the settings catalog.
func DescribeSchema(version, path string) Schema {
	schema := loadSchema()
	schema.Version = version
	schema.ConfigPath = path
	return schema
}

func (n *SettingNode) child(key string) *SettingNode {
	for _, child := range n.Children {
		if child.Key == key {
			return child
		}
	}
	return nil
}

func childPath(parent, key string) string {
	if parent == "" {
		return key
	}
	return parent + "." + key
}
