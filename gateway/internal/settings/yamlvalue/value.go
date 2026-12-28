// Package yamlvalue reads configuration and frontmatter using YAML 1.1 scalar rules.
package yamlvalue

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"regexp"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"go.yaml.in/yaml/v3"
)

type Entry struct {
	Key   any
	Value any
}

type Mapping []Entry

type Timestamp struct {
	ISO  string
	Text string
}

type Set []any

// Reference retains the identity of an anchored collection in a config document.
// The reader resolves its target before returning the document.
type Reference struct{ Target any }

func Resolve(value any) any {
	if reference, ok := value.(*Reference); ok {
		return reference.Target
	}
	return value
}

// PairSequence distinguishes PyYAML's tuple entries from ordinary lists.
type PairSequence struct {
	Tag   string
	Items []any
}

var yamlLine = regexp.MustCompile(`\bline [0-9]+\b`)

func Parse(raw []byte) (any, error) { return parse(raw, false) }

// ParseDocument retains YAML graph identity and pair types for lossless settings saves.
func ParseDocument(raw []byte) (any, error) { return parse(raw, true) }

func parse(raw []byte, preserve bool) (any, error) {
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
	if preserve {
		reader.anchors = make(map[*yaml.Node]*Reference)
		reader.anchorCost = make(map[*yaml.Node]int)
	}
	return reader.read(root.Content[0], false)
}

type yamlReader struct {
	active      map[*yaml.Node]bool
	anchors     map[*yaml.Node]*Reference
	anchorCost  map[*yaml.Node]int
	visits      int
	aliasBudget int
}

func (r *yamlReader) read(node *yaml.Node, alias bool) (any, error) {
	r.visits++
	if reference := r.anchors[node]; reference != nil {
		cost := max(1, r.anchorCost[node])
		r.visits += cost - 1
		r.aliasBudget -= cost
		if r.aliasBudget < 0 {
			return nil, errors.New("too many YAML alias expansions")
		}
		return reference, nil
	}
	if r.anchors != nil && node.Anchor != "" && (node.Kind == yaml.MappingNode || node.Kind == yaml.SequenceNode) {
		reference := &Reference{}
		r.anchors[node] = reference
		start := r.visits - 1
		var err error
		reference.Target, err = r.readValue(node, alias)
		r.anchorCost[node] = r.visits - start
		return reference, err
	}
	return r.readValue(node, alias)
}

func (r *yamlReader) readValue(node *yaml.Node, alias bool) (any, error) {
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
			keys := make(Set, 0, len(value))
			for _, entry := range value {
				keys = append(keys, entry.Key)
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
			if node.ShortTag() != "!!seq" {
				mapping, ok := Resolve(value).(Mapping)
				if !ok || len(mapping) != 1 {
					return nil, fmt.Errorf("YAML ordered map or pair requires singleton entries at line %d", child.Line)
				}
				value = []any{mapping[0].Key, mapping[0].Value}
			}
			values = append(values, value)
		}
		if r.anchors != nil && node.ShortTag() != "!!seq" {
			return PairSequence{Tag: node.ShortTag(), Items: values}, nil
		}
		return values, nil
	case yaml.ScalarNode:
		return readScalar(node, r.anchors != nil)
	default:
		return nil, fmt.Errorf("unsupported YAML value at line %d", node.Line)
	}
}

func (r *yamlReader) readMapping(node *yaml.Node, alias bool) (Mapping, error) {
	out := make(Mapping, 0, len(node.Content)/2)
	positions := make(map[any]int)
	insert := func(entry Entry) {
		key := entry.Key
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
			limit := math.Ldexp(1, strconv.IntSize-1)
			if numeric >= -limit && numeric < limit && numeric == math.Trunc(numeric) {
				key = int(numeric)
			}
		}
		if index, exists := positions[key]; exists {
			out[index].Value = entry.Value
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
		value = Resolve(value)
		if mapping, ok := value.(Mapping); ok {
			for _, entry := range mapping {
				insert(entry)
			}
			continue
		}
		if list, ok := value.([]any); ok {
			for i := len(list) - 1; i >= 0; i-- {
				mapping, ok := Resolve(list[i]).(Mapping)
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
		key = Resolve(key)
		// Mapping keys keep the existing YAML numeric identity rules.
		if n, ok := key.(json.Number); ok && strings.ContainsAny(n.String(), ".eE") {
			key, _ = n.Float64()
		}
		switch key.(type) {
		case Mapping, Set, []any, PairSequence:
			return nil, fmt.Errorf("invalid YAML mapping key at line %d", keyNode.Line)
		}
		value, err := r.read(node.Content[index+1], alias)
		if err != nil {
			return nil, err
		}
		insert(Entry{key, value})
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

func PlainTag(text string) string {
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

func readScalar(node *yaml.Node, document bool) (any, error) {
	text := node.Value
	tag := "!!str"
	if node.Style&yaml.TaggedStyle != 0 {
		tag = node.ShortTag()
	} else if node.Style == 0 {
		tag = PlainTag(text)
	}
	switch tag {
	case "!!str", "!!value":
		return text, nil
	case "!!null":
		return nil, nil
	case "!!bool":
		switch strings.ToLower(text) {
		case "on", "true", "yes":
			return true, nil
		case "off", "false", "no":
			return false, nil
		}
	case "!!int":
		if value, ok := readInt(text); ok {
			return value, nil
		}
	case "!!float":
		if value, ok := readFloat(text, document); ok {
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

// Decimal gives a decimal number a spelling recognized by both JSON and YAML 1.1.
func Decimal(text string) string {
	mantissa, exponent, scientific := strings.Cut(strings.ToLower(text), "e")
	if scientific && !strings.HasPrefix(exponent, "-") && !strings.HasPrefix(exponent, "+") {
		exponent = "+" + exponent
	}
	whole, fraction, _ := strings.Cut(strings.TrimLeft(mantissa, "+-"), ".")
	whole = strings.TrimLeft(whole, "0")
	if whole == "" {
		whole = "0"
	}
	if strings.HasPrefix(mantissa, "-") {
		whole = "-" + whole
	}
	if fraction == "" {
		fraction = "0"
	}
	if scientific {
		fraction += "e" + exponent
	}
	return whole + "." + fraction
}

func readFloat(text string, document bool) (any, bool) {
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
		// YAML 1.1 base-60 floats have a decimal fraction only in the last
		// component. Convert the whole part exactly and keep the fraction.
		whole, fraction, _ := strings.Cut(text, ".")
		if !yamlFloat.MatchString(whole + "." + fraction) {
			return nil, false
		}
		integer, ok := readInt(strings.TrimLeft(whole, "+-"))
		if !ok {
			return nil, false
		}
		sign := ""
		if strings.HasPrefix(text, "-") {
			sign = "-"
		}
		text = sign + fmt.Sprint(integer) + "." + fraction
	}
	value, err := strconv.ParseFloat(text, 64)
	if err != nil && !errors.Is(err, strconv.ErrRange) {
		return nil, false
	}
	if !document {
		return value, true
	}
	// Never fall back to a rounded value for an explicit !!float tag.
	n := Decimal(text)
	return json.Number(n), json.Valid([]byte(n))
}

func readTime(text string) (Timestamp, bool) {
	if yamlDate.MatchString(text) {
		_, err := time.Parse(time.DateOnly, text)
		return Timestamp{ISO: text, Text: text}, err == nil
	}
	parts := yamlDateTime.FindStringSubmatch(text)
	if parts == nil {
		return Timestamp{}, false
	}
	pad := func(part string) string {
		if len(part) == 1 {
			return "0" + part
		}
		return part
	}
	stamp := parts[1] + "-" + pad(parts[2]) + "-" + pad(parts[3]) + "T" + pad(parts[4]) + ":" + parts[5] + ":" + parts[6]
	if _, err := time.Parse("2006-01-02T15:04:05", stamp); err != nil {
		return Timestamp{}, false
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
	return Timestamp{ISO: stamp, Text: strings.Replace(stamp, "T", " ", 1)}, true
}

func String(value any) string {
	switch value := value.(type) {
	case nil:
		return "None"
	case bool:
		if value {
			return "True"
		}
		return "False"
	case Timestamp:
		return value.Text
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
