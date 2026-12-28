package settings

import (
	"bytes"
	"encoding/json"
	"fmt"
	"math"
	"regexp"
	"strconv"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

type ProblemKind string

const (
	MissingRequired  ProblemKind = "missing_required"
	InvalidValue     ProblemKind = "invalid_value"
	EmptyList        ProblemKind = "empty_list"
	Duplicate        ProblemKind = "duplicate"
	Conflict         ProblemKind = "conflict"
	UnknownReference ProblemKind = "unknown_reference"
)

type Problem struct {
	Path    *string     `json:"path"`
	Kind    ProblemKind `json:"kind"`
	Message string      `json:"message"`
	Hint    *string     `json:"hint"`
}

func problem(path string, kind ProblemKind, message, hint string) Problem {
	p := Problem{Kind: kind, Message: message}
	if path != "" {
		p.Path = &path
	}
	if hint != "" {
		p.Hint = &hint
	}
	return p
}

const repairHint = "修复 config.yaml（或从 config.yaml.bak 恢复）后重试"

func documentProblem(message string) Problem {
	return problem("", InvalidValue, message, repairHint)
}

// MergeProblems gives current disk diagnostics precedence over setup diagnostics.
func MergeProblems(disk, setup []Problem) []Problem {
	type key struct {
		path string
		kind ProblemKind
	}
	keyFor := func(p Problem) key {
		if p.Path == nil {
			return key{kind: p.Kind}
		}
		return key{*p.Path, p.Kind}
	}
	merged := append([]Problem{}, disk...)
	seen := make(map[key]bool)
	for _, p := range merged {
		seen[keyFor(p)] = true
	}
	for _, p := range setup {
		k := keyFor(p)
		if !seen[k] {
			merged = append(merged, p)
			seen[k] = true
		}
	}
	return merged
}

type missingValue struct{}

var missing = missingValue{}

func getField(object map[string]any, key string) any {
	if value, ok := object[key]; ok {
		return value
	}
	return missing
}

func getIndex(list []any, index int) any {
	if index < len(list) {
		return list[index]
	}
	return missing
}

func indexPath(path string, index int) string {
	return path + "[" + strconv.Itoa(index) + "]"
}

// Validate builds a detached effective snapshot from an explicitly provided document.
func Validate(values map[string]any) (*Config, []Problem) {
	problems := []Problem{}
	verified := validateField(catalog, values, "", &problems).(map[string]any)
	problems = append(problems, crossProblems(verified)...)
	if len(problems) > 0 {
		return nil, problems
	}
	projected, cyclic := projectRuntime(verified)
	if cyclic {
		return nil, []Problem{documentProblem("config.yaml 无法解析：运行设置中含循环 YAML 引用")}
	}
	data, err := json.Marshal(projected)
	if err != nil {
		return nil, []Problem{documentProblem("config.yaml 无法解析：配置值不能转换为 JSON")}
	}
	var effective Values
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	if err := decoder.Decode(&effective); err != nil {
		return nil, []Problem{documentProblem("config.yaml 无法解析：配置值无法转换为运行设置")}
	}
	return &Config{values: effective}, problems
}

func validateField(node *SettingNode, raw any, path string, problems *[]Problem) any {
	if raw == missing {
		switch {
		case node.Required:
			*problems = append(*problems, problem(path, MissingRequired, "Field required", ""))
			return missing
		case !node.HasDefault:
			return missing
		}
		switch node.Kind {
		case "object", "map":
			raw = map[string]any{}
		case "list":
			raw = []any{}
		default:
			raw = node.Default
		}
	}
	if raw == nil && node.Nullable {
		return nil
	}
	message, hint := "", ""
	switch node.Kind {
	case "object":
		if object, ok := raw.(map[string]any); ok {
			before := len(*problems)
			out := make(map[string]any, len(node.Children))
			for _, child := range node.Children {
				value := validateField(child, getField(object, child.Key), childPath(path, child.Key), problems)
				if value != missing {
					out[child.Key] = value
				}
			}
			if node.Path == "providers[]" && len(*problems) == before {
				if duplicates := duplicateModelNames(modelDeclarations([]any{out})[0]); len(duplicates) != 0 {
					*problems = append(*problems, problem(path, InvalidValue, duplicates[0].Message, ""))
				}
			}
			return out
		}
		message = "Input should be a valid dictionary or object"
		if _, ok := raw.(string); ok && node.Path == "providers[].models[]" {
			hint = "模型声明只接受对象形态：把 `- dfmodel` 写成 `- name: dfmodel`（id 缺省 = 调用名）"
		}
	case "list":
		if list, ok := raw.([]any); ok {
			out := make([]any, len(list))
			for index, value := range list {
				out[index] = validateField(node.Element, value, indexPath(path, index), problems)
			}
			return out
		}
		message = "Input should be a valid list"
	case "map":
		if items := asMapping(raw); items != nil {
			if node.Element == nil {
				return raw
			}
			out := make(map[string]any, len(items))
			for _, entry := range items {
				key := yamlvalue.String(entry.Key)
				itemPath := mapValuePath(path, key)
				if _, ok := entry.Key.(string); !ok {
					*problems = append(*problems, problem(itemPath+".[key]", InvalidValue, "Input should be a valid string", ""))
					continue
				}
				out[key] = validateField(node.Element, entry.Value, itemPath, problems)
			}
			return out
		}
		message = "Input should be a valid dictionary"
	case "str", "secret", "enum":
		value, ok := raw.(string)
		if binary, isBinary := raw.([]byte); isBinary && !node.limitedChoices && utf8.Valid(binary) {
			value, ok = string(binary), true
		}
		if !ok {
			message = "Input should be a valid string"
			break
		}
		message = validateString(node, value)
		if message == "" {
			return value
		}
	case "bool":
		if node.strict {
			if value, ok := raw.(bool); ok {
				return value
			}
		} else if value, ok := asBool(raw); ok {
			return value
		}
		message = "Input should be a valid boolean"
	case "int":
		value, ok := asInt(raw)
		if !ok {
			message = "Input should be a valid integer"
			break
		}
		message = validateNumber(node, float64(value))
		if message == "" {
			return value
		}
	case "float":
		if node.strict {
			switch raw.(type) {
			case bool, string, []byte:
				message = "Input should be a valid number"
			}
			if message != "" {
				break
			}
		}
		value, ok := asFloat(raw)
		if !ok {
			message = "Input should be a valid number"
			break
		}
		message = validateNumber(node, value)
		if message == "" {
			return value
		}
	}
	*problems = append(*problems, problem(path, InvalidValue, message, hint))
	return raw
}

func validateString(node *SettingNode, value string) string {
	if node.limitedChoices {
		var choices []string
		for _, choice := range node.Choices {
			if choice.Value == value {
				return ""
			}
			choices = append(choices, "'"+choice.Value+"'")
		}
		return "Input should be " + strings.Join(choices, " or ")
	}
	if node.MinLength != nil && utf8.RuneCountInString(value) < *node.MinLength {
		return fmt.Sprintf("String should have at least %d characters", *node.MinLength)
	}
	if node.Pattern != nil {
		matched, err := regexp.MatchString(*node.Pattern, value)
		if err != nil {
			panic(err)
		}
		if !matched {
			if node.Path == "providers[].name" {
				return fmt.Sprintf("provider name must match %s, got: '%s'", *node.Pattern, value)
			}
			return "String should match pattern '" + *node.Pattern + "'"
		}
	}
	switch node.Path {
	case "providers[].models[].name":
		if strings.TrimSpace(value) == "" {
			return "model name must be non-empty"
		}
		if strings.TrimSpace(value) != value {
			return fmt.Sprintf("model name must not have leading/trailing whitespace, got: '%s'", value)
		}
	case "providers[].models[].id":
		switch {
		case value != strings.TrimSpace(value):
			return fmt.Sprintf("model id must not have leading/trailing whitespace, got: '%s'", value)
		case value == "":
			return "model id must be non-empty"
		case utf8.RuneCountInString(value) > 128:
			return fmt.Sprintf("model id must be at most 128 chars, got %d", utf8.RuneCountInString(value))
		case strings.ContainsFunc(value, func(r rune) bool { return r < 0x20 || r == 0x7f }):
			return fmt.Sprintf("model id must not contain control characters, got: '%s'", value)
		}
	case "gateway.auth.keys[].key":
		if value == "" || strings.ContainsFunc(value, func(r rune) bool { return r < 0x20 || r > 0x7e }) {
			return "API key must contain only ASCII printable characters (0x20-0x7E)"
		}
	}
	return ""
}

func validateNumber(node *SettingNode, value float64) string {
	if math.IsNaN(value) || math.IsInf(value, 0) {
		return "Input should be a finite number"
	}
	if node.Min != nil {
		if node.ExclusiveMin && value <= *node.Min {
			return fmt.Sprintf("Input should be greater than %g", *node.Min)
		}
		if !node.ExclusiveMin && value < *node.Min {
			return fmt.Sprintf("Input should be greater than or equal to %g", *node.Min)
		}
	}
	if node.Max != nil {
		if node.ExclusiveMax && value >= *node.Max {
			return fmt.Sprintf("Input should be less than %g", *node.Max)
		}
		if !node.ExclusiveMax && value > *node.Max {
			return fmt.Sprintf("Input should be less than or equal to %g", *node.Max)
		}
	}
	switch node.Path {
	case "providers[].image_max_bytes":
		if value <= 0 {
			return fmt.Sprintf("image_max_bytes must be > 0 when set, got: %g", value)
		}
	case "tool_result_truncate.keep_chars":
		if value < 0 {
			return "keep_chars must be >= 0"
		}
	}
	return ""
}

func asBool(raw any) (bool, bool) {
	switch value := raw.(type) {
	case bool:
		return value, true
	case string:
		switch strings.ToLower(value) {
		case "1", "on", "t", "true", "y", "yes":
			return true, true
		case "0", "off", "f", "false", "n", "no":
			return false, true
		}
	case []byte:
		return asBool(string(value))
	default:
		number, ok := asInt(value)
		return number == 1, ok && (number == 0 || number == 1)
	}
	return false, false
}

var integerText = regexp.MustCompile(`^[+-]?[0-9](?:_?[0-9])*(?:\.0+)?$`)

func asInt(raw any) (int, bool) {
	switch value := raw.(type) {
	case int:
		return value, true
	case int64:
		return int(value), int64(int(value)) == value
	case uint64:
		converted := int(value)
		return converted, converted >= 0 && uint64(converted) == value
	case json.Number:
		if !strings.ContainsAny(value.String(), ".eE") {
			n, err := strconv.Atoi(value.String())
			return n, err == nil
		}
		// A rounded fraction must never grant YOLO or change an integer setting.
		d, ok := splitDecimal(value)
		if !ok || d.power < 0 || d.power > 18 {
			return 0, false
		}
		n, err := strconv.Atoi(d.digits + strings.Repeat("0", d.power))
		return n, err == nil
	case string:
		text := strings.TrimSpace(value)
		if !integerText.MatchString(text) {
			return 0, false
		}
		whole, _, _ := strings.Cut(text, ".")
		parsed, err := strconv.Atoi(strings.ReplaceAll(whole, "_", ""))
		return parsed, err == nil
	case []byte:
		return asInt(string(value))
	}
	value, ok := asFloat(raw)
	limit := math.Ldexp(1, strconv.IntSize-1)
	if !ok || value < -limit || value >= limit || value != math.Trunc(value) {
		return 0, false
	}
	return int(value), true
}

func asFloat(raw any) (float64, bool) {
	switch value := raw.(type) {
	case float64:
		return value, true
	case float32:
		return float64(value), true
	case int:
		return float64(value), true
	case int64:
		return float64(value), true
	case uint64:
		return float64(value), true
	case bool:
		if value {
			return 1, true
		}
		return 0, true
	case json.Number:
		parsed, err := value.Float64()
		return parsed, err == nil
	case string:
		parsed, err := strconv.ParseFloat(strings.TrimSpace(value), 64)
		return parsed, err == nil
	case []byte:
		return asFloat(string(value))
	default:
		return 0, false
	}
}
