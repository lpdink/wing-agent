package settings

import (
	"encoding/base64"
	"encoding/json"
	"math"
	"slices"
	"strings"
	"unicode/utf8"

	"go.yaml.in/yaml/v3"
)

const unknownKeyNote = "# unknown key (not recognized by this wing version)"

type emitter struct {
	lines []string
	extra []extraKey
	used  map[string]bool
}

func emitConfig(values map[string]any, extras []extraKey) string {
	e := emitter{
		lines: []string{"# wing-agent configuration — $WING_HOME/core/config.yaml"},
		extra: extras,
		used:  make(map[string]bool),
	}
	section := ""
	for _, node := range catalog.Children {
		if node.Section != nil && *node.Section != section {
			section = *node.Section
			banner := "# ── " + section + " "
			e.lines = append(e.lines, "", banner+strings.Repeat("─", max(0, 64-utf8.RuneCountInString(banner))))
		}
		e.field(node, getField(values, node.Key), node.Key, 0, false, true)
	}
	e.extras("", 0)
	for _, entry := range extras {
		if !e.used[entry.parent] {
			e.lines = append(e.lines, "")
			e.line(0, unknownKeyNote, false)
			e.raw(quoteKey(entry.key)+":", entry.value, 0, false)
		}
	}
	return strings.Join(e.lines, "\n") + "\n"
}

func (e *emitter) line(indent int, text string, commented bool) {
	if commented {
		text = "# " + text
	}
	e.lines = append(e.lines, strings.Repeat(" ", indent)+text)
}

func (e *emitter) field(node *SettingNode, value any, path string, indent int, commented, defaults bool) {
	key := node.Key + ":"
	if value == missing {
		if !defaults || (!node.Required && !node.HasDefault) {
			return
		}
		commented = true
		switch node.Kind {
		case "object":
			value = map[string]any{}
		case "list":
			value = []any{}
		case "map":
			value = map[string]any{}
		default:
			value = node.Default
			if value == nil && !node.Required {
				return
			}
		}
	}
	if object, ok := value.(map[string]any); ok && node.Kind == "object" {
		if len(object) == 0 && !commented && !e.hasExtras(path) {
			e.line(indent, key+" {}", false)
			return
		}
		start := len(e.lines)
		e.line(indent, key, commented)
		e.children(node, object, path, indent+2, commented, defaults)
		if len(e.lines) == start+1 {
			e.lines[start] += " {}"
		}
		return
	}
	if list, ok := value.([]any); ok && node.Kind == "list" {
		if len(list) == 0 {
			e.line(indent, key+" []", commented)
			return
		}
		e.line(indent, key, commented)
		for index, item := range list {
			e.listItem(node.Element, item, indexPath(path, index), indent+2, commented, defaults && index == 0)
		}
		return
	}
	e.raw(key, value, indent, commented)
}

func (e *emitter) children(node *SettingNode, values map[string]any, path string, indent int, commented, defaults bool) {
	for _, child := range node.Children {
		e.field(child, getField(values, child.Key), childPath(path, child.Key), indent, commented, defaults)
	}
	if !commented {
		e.extras(path, indent)
	}
}

func (e *emitter) hasExtras(path string) bool {
	for _, entry := range e.extra {
		if entry.parent == path {
			return true
		}
	}
	return false
}

func (e *emitter) extras(path string, indent int) {
	e.used[path] = true
	for _, entry := range e.extra {
		if entry.parent == path {
			e.line(indent, unknownKeyNote, false)
			e.raw(quoteKey(entry.key)+":", entry.value, indent, false)
		}
	}
}

func (e *emitter) listItem(node *SettingNode, value any, path string, indent int, commented, defaults bool) {
	if object, ok := value.(map[string]any); ok && node.Kind == "object" {
		if len(object) == 0 {
			e.line(indent, "- {}", commented)
			return
		}
		start := len(e.lines)
		e.children(node, object, path, indent+2, commented, defaults)
		for index := start; index < len(e.lines); index++ {
			content := e.lines[index][indent+2:]
			if strings.HasPrefix(content, "# ") {
				continue
			}
			e.lines[index] = strings.Repeat(" ", indent) + "- " + content
			return
		}
		e.line(indent, "- {}", commented)
		return
	}
	e.raw("-", value, indent, commented)
}

func (e *emitter) raw(prefix string, value any, indent int, commented bool) {
	switch value := value.(type) {
	case map[string]any:
		mapping := make(yamlMapping, 0, len(value))
		keys := make([]string, 0, len(value))
		for key := range value {
			keys = append(keys, key)
		}
		slices.Sort(keys)
		for _, key := range keys {
			mapping = append(mapping, yamlEntry{key, value[key]})
		}
		e.raw(prefix, mapping, indent, commented)
	case yamlMapping:
		if len(value) == 0 {
			e.line(indent, prefix+" {}", commented)
			return
		}
		e.line(indent, prefix, commented)
		for _, entry := range value {
			key := scalarText(entry.key)
			if text, ok := entry.key.(string); ok {
				key = quoteKey(text)
			}
			e.raw(key+":", entry.value, indent+2, commented)
		}
	case []any:
		if len(value) == 0 {
			e.line(indent, prefix+" []", commented)
			return
		}
		e.line(indent, prefix, commented)
		for _, item := range value {
			e.raw("-", item, indent+2, commented)
		}
	case yamlSet:
		if len(value) == 0 {
			e.line(indent, prefix+" !!set {}", commented)
			return
		}
		e.line(indent, prefix+" !!set", commented)
		for _, item := range value {
			key := scalarText(item)
			if text, ok := item.(string); ok {
				key = quoteKey(text)
			}
			e.line(indent+2, key+": null", commented)
		}
	default:
		e.line(indent, prefix+" "+scalarText(value), commented)
	}
}

func scalarText(value any) string {
	switch value := value.(type) {
	case nil:
		return "null"
	case string:
		if safePlainString(value) {
			return value
		}
		return quoteYAML(value)
	case bool:
		if value {
			return "true"
		}
		return "false"
	case json.Number:
		if strings.ContainsAny(string(value), ".eE") {
			if number, err := value.Float64(); err == nil {
				return scalarText(number)
			}
		}
		return string(value)
	case float64:
		if math.IsNaN(value) {
			return ".nan"
		}
		if math.IsInf(value, 1) {
			return ".inf"
		}
		if math.IsInf(value, -1) {
			return "-.inf"
		}
		text := pythonScalar(value)
		if whole, exponent, scientific := strings.Cut(text, "e"); scientific && !strings.Contains(whole, ".") {
			return whole + ".0e" + exponent
		}
		return text
	case yamlTime:
		return value.value
	case []byte:
		return "!!binary " + quoteYAML(base64.StdEncoding.EncodeToString(value))
	default:
		return pythonScalar(value)
	}
}

func safePlainString(value string) bool {
	if value == "" || strings.TrimSpace(value) != value || strings.ContainsAny(value, "\r\n\t\u0085\u2028\u2029") || plainTag(value) != "!!str" {
		return false
	}
	loaded, err := parseYAML([]byte("value: " + value))
	mapping, ok := loaded.(yamlMapping)
	return err == nil && ok && len(mapping) == 1 && mapping[0].value == value
}

func quoteKey(key string) string {
	if safePlainString(key) {
		loaded, err := parseYAML([]byte(key + ": null"))
		mapping, ok := loaded.(yamlMapping)
		if err == nil && ok && len(mapping) == 1 && mapping[0].key == key {
			return key
		}
	}
	return quoteYAML(key)
}

func quoteYAML(value string) string {
	node := yaml.Node{Kind: yaml.ScalarNode, Style: yaml.DoubleQuotedStyle, Tag: "!!str", Value: value}
	data, err := yaml.Marshal(&node)
	if err != nil {
		panic(err)
	}
	return strings.TrimSuffix(string(data), "\n")
}
