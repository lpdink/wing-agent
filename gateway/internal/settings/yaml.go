package settings

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"reflect"
	"regexp"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"go.yaml.in/yaml/v3"
)

type yamlEntry struct {
	key   any
	value any
}

type yamlMapping []yamlEntry

type yamlTime struct {
	value string
	text  string
}

type yamlSet []any

var yamlLine = regexp.MustCompile(`\bline [0-9]+\b`)

func parseYAML(raw []byte) (any, error) {
	if !utf8.Valid(raw) {
		return nil, errors.New("invalid UTF-8")
	}
	decoder := yaml.NewDecoder(bytes.NewReader(raw))
	var root yaml.Node
	if err := decoder.Decode(&root); err != nil {
		if errors.Is(err, io.EOF) {
			return nil, nil
		}
		// Diagnostics can reach unauthenticated setup clients. Parser messages may include input.
		if line := yamlLine.FindString(err.Error()); line != "" {
			return nil, fmt.Errorf("syntax error at %s", line)
		}
		return nil, errors.New("syntax error")
	}
	var next yaml.Node
	if err := decoder.Decode(&next); !errors.Is(err, io.EOF) {
		return nil, errors.New("expected one YAML document")
	}
	reader := yamlReader{active: make(map[*yaml.Node]bool), aliasBudget: max(10000, len(raw)*16)}
	return reader.read(root.Content[0], false)
}

type yamlReader struct {
	active      map[*yaml.Node]bool
	aliasBudget int
}

func (r *yamlReader) read(node *yaml.Node, alias bool) (any, error) {
	if r.active[node] {
		return nil, errors.New("recursive YAML alias")
	}
	if alias {
		r.aliasBudget--
		if r.aliasBudget < 0 {
			return nil, errors.New("too many YAML alias expansions")
		}
	}
	r.active[node] = true
	defer delete(r.active, node)
	if node.Kind == yaml.AliasNode {
		return r.read(node.Alias, true)
	}
	switch node.Kind {
	case yaml.MappingNode:
		if node.ShortTag() != "!!map" && node.ShortTag() != "!!set" {
			return nil, fmt.Errorf("unsupported YAML mapping tag at line %d", node.Line)
		}
		value, err := r.readMapping(node, alias)
		if err == nil && node.ShortTag() == "!!set" {
			keys := make(yamlSet, 0, len(value))
			for _, entry := range value {
				keys = append(keys, entry.key)
			}
			return keys, nil
		}
		return value, err
	case yaml.SequenceNode:
		if node.ShortTag() != "!!seq" && node.ShortTag() != "!!omap" && node.ShortTag() != "!!pairs" {
			return nil, fmt.Errorf("unsupported YAML sequence tag at line %d", node.Line)
		}
		values := make([]any, 0, len(node.Content))
		for _, child := range node.Content {
			value, err := r.read(child, alias)
			if err != nil {
				return nil, err
			}
			values = append(values, value)
		}
		return values, nil
	case yaml.ScalarNode:
		return readScalar(node)
	default:
		return nil, fmt.Errorf("unsupported YAML value at line %d", node.Line)
	}
}

func (r *yamlReader) readMapping(node *yaml.Node, alias bool) (yamlMapping, error) {
	out := make(yamlMapping, 0, len(node.Content)/2)
	positions := make(map[any]int)
	insert := func(entry yamlEntry) {
		key := entry.key
		if binary, ok := key.([]byte); ok {
			key = struct{ binary string }{string(binary)}
		}
		if numeric, ok := key.(bool); ok {
			key = 0
			if numeric {
				key = 1
			}
		}
		if numeric, ok := key.(float64); ok {
			if integer, fits := asInt(numeric); fits {
				key = integer
			}
		}
		if index, exists := positions[key]; exists {
			out[index].value = entry.value
			return
		}
		positions[key] = len(out)
		out = append(out, entry)
	}
	for index := 0; index < len(node.Content); index += 2 {
		keyNode := node.Content[index]
		if keyNode.ShortTag() != "!!merge" {
			continue
		}
		value, err := r.read(node.Content[index+1], alias)
		if err != nil {
			return nil, err
		}
		if mapping, ok := value.(yamlMapping); ok {
			for _, entry := range mapping {
				insert(entry)
			}
			continue
		}
		if list, ok := value.([]any); ok {
			for i := len(list) - 1; i >= 0; i-- {
				mapping, ok := list[i].(yamlMapping)
				if !ok {
					return nil, fmt.Errorf("YAML merge requires a mapping at line %d", keyNode.Line)
				}
				for _, entry := range mapping {
					insert(entry)
				}
			}
			continue
		}
		return nil, fmt.Errorf("YAML merge requires a mapping at line %d", keyNode.Line)
	}
	for index := 0; index < len(node.Content); index += 2 {
		keyNode := node.Content[index]
		if keyNode.ShortTag() == "!!merge" {
			continue
		}
		key, err := r.read(keyNode, alias)
		if err != nil {
			return nil, err
		}
		switch key.(type) {
		case yamlMapping, yamlSet, []any:
			return nil, fmt.Errorf("invalid YAML mapping key at line %d", keyNode.Line)
		}
		value, err := r.read(node.Content[index+1], alias)
		if err != nil {
			return nil, err
		}
		insert(yamlEntry{key, value})
	}
	return out, nil
}

var (
	yamlBool     = regexp.MustCompile(`^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$`)
	yamlInt      = regexp.MustCompile(`^[+-]?(?:0b[01_]+|0[0-7_]+|0|[1-9][0-9_]*|0x[0-9a-fA-F_]+|[1-9][0-9_]*(?::[0-5]?[0-9])+)$`)
	yamlFloat    = regexp.MustCompile(`^(?:[+-]?[0-9][0-9_]*\.[0-9_]*(?:[eE][+-][0-9]+)?|\.[0-9][0-9_]*(?:[eE][+-][0-9]+)?|[+-]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[+-]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$`)
	yamlDateTime = regexp.MustCompile(`^([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})(?:[Tt]|[ \t]+)([0-9]{1,2}):([0-9]{2}):([0-9]{2})(\.[0-9]*)?(?:[ \t]*(Z|([+-])([0-9]{1,2})(?::([0-9]{2}))?))?$`)
	yamlDate     = regexp.MustCompile(`^[0-9]{4}-[0-9]{2}-[0-9]{2}$`)
)

func plainTag(text string) string {
	switch {
	case text == "" || text == "~" || text == "null" || text == "Null" || text == "NULL":
		return "!!null"
	case yamlBool.MatchString(text):
		return "!!bool"
	case yamlFloat.MatchString(text):
		return "!!float"
	case yamlInt.MatchString(text):
		return "!!int"
	case yamlDate.MatchString(text) || yamlDateTime.MatchString(text):
		return "!!timestamp"
	default:
		return "!!str"
	}
}

func readScalar(node *yaml.Node) (any, error) {
	text := node.Value
	tag := "!!str"
	if node.Style&yaml.TaggedStyle != 0 {
		tag = node.ShortTag()
	} else if node.Style == 0 {
		tag = plainTag(text)
	}
	switch tag {
	case "!!str", "!!value":
		return text, nil
	case "!!null":
		return nil, nil
	case "!!bool":
		if value, ok := asBool(text); ok {
			return value, nil
		}
	case "!!int":
		if value, ok := readInt(text); ok {
			return value, nil
		}
	case "!!float":
		if value, ok := readFloat(text); ok {
			return value, nil
		}
	case "!!timestamp":
		if value, ok := readTime(text); ok {
			return value, nil
		}
	case "!!binary":
		text = strings.NewReplacer(" ", "", "\t", "").Replace(text)
		if value, err := base64.StdEncoding.DecodeString(text); err == nil {
			return value, nil
		}
	}
	return nil, fmt.Errorf("invalid YAML scalar tag or value at line %d", node.Line)
}

func readInt(text string) (any, bool) {
	text = strings.ReplaceAll(text, "_", "")
	negative := strings.HasPrefix(text, "-")
	text = strings.TrimLeft(text, "+-")
	value := new(big.Int)
	if strings.Contains(text, ":") {
		for _, digit := range strings.Split(text, ":") {
			part, ok := new(big.Int).SetString(digit, 10)
			if !ok {
				return nil, false
			}
			value.Mul(value, big.NewInt(60)).Add(value, part)
		}
	} else if _, ok := value.SetString(text, 0); !ok {
		return nil, false
	}
	if negative {
		value.Neg(value)
	}
	if value.IsInt64() {
		return int(value.Int64()), true
	}
	return json.Number(value.String()), true
}

func readFloat(text string) (float64, bool) {
	text = strings.ToLower(strings.ReplaceAll(text, "_", ""))
	switch text {
	case ".nan":
		return math.NaN(), true
	case ".inf", "+.inf":
		return math.Inf(1), true
	case "-.inf":
		return math.Inf(-1), true
	}
	if strings.Contains(text, ":") {
		value := 0.0
		for _, digit := range strings.Split(strings.TrimLeft(text, "+-"), ":") {
			part, err := strconv.ParseFloat(digit, 64)
			if err != nil {
				return 0, false
			}
			value = value*60 + part
		}
		if strings.HasPrefix(text, "-") {
			value = -value
		}
		return value, true
	}
	value, err := strconv.ParseFloat(text, 64)
	return value, err == nil || errors.Is(err, strconv.ErrRange)
}

func readTime(text string) (yamlTime, bool) {
	if yamlDate.MatchString(text) {
		_, err := time.Parse(time.DateOnly, text)
		return yamlTime{value: text, text: text}, err == nil
	}
	parts := yamlDateTime.FindStringSubmatch(text)
	if parts == nil {
		return yamlTime{}, false
	}
	pad := func(part string) string {
		if len(part) == 1 {
			return "0" + part
		}
		return part
	}
	stamp := parts[1] + "-" + pad(parts[2]) + "-" + pad(parts[3]) + "T" + pad(parts[4]) + ":" + parts[5] + ":" + parts[6]
	if _, err := time.Parse("2006-01-02T15:04:05", stamp); err != nil {
		return yamlTime{}, false
	}
	fraction := strings.TrimPrefix(parts[7], ".")
	if strings.Trim(fraction, "0") != "" {
		stamp += "." + (fraction + "000000")[:6]
	}
	if parts[8] == "Z" {
		stamp += "+00:00"
	} else if parts[8] != "" {
		minute := parts[11]
		if minute == "" {
			minute = "00"
		}
		stamp += parts[9] + pad(parts[10]) + ":" + minute
	}
	return yamlTime{value: stamp, text: strings.Replace(stamp, "T", " ", 1)}, true
}

func pythonScalar(value any) string {
	switch value := value.(type) {
	case nil:
		return "None"
	case bool:
		if value {
			return "True"
		}
		return "False"
	case yamlTime:
		return value.text
	case float64:
		if math.IsNaN(value) {
			return "nan"
		}
		if math.IsInf(value, 1) {
			return "inf"
		}
		if math.IsInf(value, -1) {
			return "-inf"
		}
		text := strconv.FormatFloat(value, 'g', -1, 64)
		if !strings.ContainsAny(text, ".eE") {
			text += ".0"
		}
		return text
	default:
		return fmt.Sprint(value)
	}
}

func projectValue(value any) any {
	switch value := value.(type) {
	case yamlMapping:
		out := make(map[string]any, len(value))
		for _, entry := range value {
			out[pythonScalar(entry.key)] = projectValue(entry.value)
		}
		return out
	case map[string]any:
		out := make(map[string]any, len(value))
		for key, item := range value {
			out[key] = projectValue(item)
		}
		return out
	case []any:
		out := make([]any, len(value))
		for i, item := range value {
			out[i] = projectValue(item)
		}
		return out
	case yamlSet:
		return projectValue([]any(value))
	case yamlTime:
		return value.value
	case []byte:
		return strings.ToValidUTF8(string(value), "\uFFFD")
	case int:
		return json.Number(strconv.Itoa(value))
	case json.Number:
		if strings.ContainsAny(string(value), ".eE") {
			if number, err := value.Float64(); err == nil {
				return projectValue(number)
			}
		}
		return value
	case float64:
		if math.IsNaN(value) || math.IsInf(value, 0) {
			return nil
		}
		return json.Number(pythonScalar(value))
	default:
		return value
	}
}

func yamlType(value any) string {
	switch value.(type) {
	case yamlSet:
		return "set"
	case []any:
		return "list"
	case []byte:
		return "bytes"
	case yamlTime:
		return "date"
	case json.Number:
		return "int"
	case string:
		return "str"
	case float64:
		return "float"
	default:
		return reflect.TypeOf(value).Name()
	}
}
