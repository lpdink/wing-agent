package settings

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"math"
	"slices"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
	"go.yaml.in/yaml/v3"
)

const unknownKeyNote = "# unknown key (not recognized by this wing version)"

type emitter struct {
	lines     []string
	extra     []extraKey
	used      map[string]bool
	extraKeys map[string]map[string]bool
	placed    []extraKey
	anchors   map[*yamlvalue.Reference]string
	problems  []Problem
}

func emitConfig(values map[string]any, extras []extraKey) (string, []extraKey, []Problem) {
	e := emitter{
		lines:     []string{"# wing-agent configuration — $WING_HOME/core/config.yaml"},
		extra:     extras,
		used:      make(map[string]bool),
		extraKeys: make(map[string]map[string]bool),
		anchors:   make(map[*yamlvalue.Reference]string),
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
			e.extraField(entry, "", 0)
		}
	}
	return strings.Join(e.lines, "\n") + "\n", e.placed, e.problems
}

func (e *emitter) line(indent int, text string, commented bool) {
	if commented {
		text = "# " + text
	}
	e.lines = append(e.lines, strings.Repeat(" ", indent)+text)
}

func (e *emitter) field(node *SettingNode, value any, path string, indent int, commented, defaults bool) {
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
	key := e.keyPrefix(quoteKey(node.Key), indent, commented)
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
	if object, ok := value.(map[string]any); ok && node.Kind == "map" && node.Element != nil {
		if len(object) == 0 {
			e.line(indent, key+" {}", commented)
			return
		}
		e.line(indent, key, commented)
		keys := make([]string, 0, len(object))
		for alias := range object {
			keys = append(keys, alias)
		}
		slices.Sort(keys)
		for _, alias := range keys {
			element := *node.Element
			element.Key = alias
			e.field(&element, object[alias], mapValuePath(path, alias), indent+2, commented, false)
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
			e.extraField(entry, path, indent)
		}
	}
}

func (e *emitter) extraField(entry extraKey, destination string, indent int) {
	keys := e.extraKeys[destination]
	if keys == nil {
		keys = make(map[string]bool)
		e.extraKeys[destination] = keys
	}
	if keys[entry.key] || (destination == "" && catalog.child(entry.key) != nil) {
		e.problems = append(e.problems, yamlWriteProblem("请手工整理 config.yaml 中保存后会重名的未知键，再重试"))
		return
	}
	keys[entry.key] = true
	e.placed = append(e.placed, extraKey{destination, entry.key, entry.value})
	e.line(indent, unknownKeyNote, false)
	e.keyed(quoteKey(entry.key), entry.value, indent, false)
}

func (e *emitter) keyPrefix(key string, indent int, commented bool) string {
	if utf8.RuneCountInString(key) > 1024 {
		e.line(indent, "? "+key, commented)
		return ":"
	}
	return key + ":"
}

func (e *emitter) keyed(key string, value any, indent int, commented bool) {
	e.raw(e.keyPrefix(key, indent, commented), value, indent, commented)
}

func (e *emitter) listItem(node *SettingNode, value any, path string, indent int, commented, defaults bool) {
	if object, ok := value.(map[string]any); ok && node.Kind == "object" {
		if len(object) == 0 && !e.hasExtras(path) {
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
	case *yamlvalue.Reference:
		if anchor, exists := e.anchors[value]; exists {
			e.line(indent, prefix+" *"+anchor, commented)
			return
		}
		anchor := fmt.Sprintf("id%03d", len(e.anchors)+1)
		e.anchors[value] = anchor
		e.raw(prefix+" &"+anchor, value.Target, indent, commented)
	case yamlvalue.PairSequence:
		e.problems = append(e.problems, yamlWriteProblem("请在 config.yaml 中查找 "+value.Tag+"，手工改写为普通 YAML 列表或映射后重试"))
	case map[string]any:
		mapping := make(yamlvalue.Mapping, 0, len(value))
		keys := make([]string, 0, len(value))
		for key := range value {
			keys = append(keys, key)
		}
		slices.Sort(keys)
		for _, key := range keys {
			mapping = append(mapping, yamlvalue.Entry{Key: key, Value: value[key]})
		}
		e.raw(prefix, mapping, indent, commented)
	case yamlvalue.Mapping:
		if len(value) == 0 {
			e.line(indent, prefix+" {}", commented)
			return
		}
		e.line(indent, prefix, commented)
		for _, entry := range value {
			key := scalarText(entry.Key)
			if text, ok := entry.Key.(string); ok {
				key = quoteKey(text)
			}
			e.keyed(key, entry.Value, indent+2, commented)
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
	case yamlvalue.Set:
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
			e.keyed(key, nil, indent+2, commented)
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
	case float32:
		return scalarText(float64(value))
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
		text := yamlvalue.String(value)
		if whole, exponent, scientific := strings.Cut(text, "e"); scientific && !strings.Contains(whole, ".") {
			return whole + ".0e" + exponent
		}
		return text
	case yamlvalue.Timestamp:
		return value.ISO
	case []byte:
		return "!!binary " + quoteYAML(base64.StdEncoding.EncodeToString(value))
	default:
		return yamlvalue.String(value)
	}
}

func safePlainString(value string) bool {
	if value == "" || strings.TrimSpace(value) != value || yamlvalue.PlainTag(value) != "!!str" ||
		strings.ContainsFunc(value, func(r rune) bool {
			return r < 0x20 || r >= 0x7f && r <= 0x9f || r == '\u2028' || r == '\u2029' || r == '\ufffe' || r == '\uffff'
		}) {
		return false
	}
	loaded, err := yamlvalue.Parse([]byte("value: " + value))
	mapping, ok := loaded.(yamlvalue.Mapping)
	return err == nil && ok && len(mapping) == 1 && mapping[0].Value == value
}

func quoteKey(key string) string {
	if safePlainString(key) {
		loaded, err := yamlvalue.Parse([]byte(key + ": null"))
		mapping, ok := loaded.(yamlvalue.Mapping)
		if err == nil && ok && len(mapping) == 1 && mapping[0].Key == key {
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
