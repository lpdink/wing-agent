package settings

import (
	"bytes"
	"encoding/json"
	"regexp"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

var simplePathKey = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

func mapValuePath(path, key string) string {
	if simplePathKey.MatchString(key) {
		return childPath(path, key)
	}
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	_ = encoder.Encode(key)
	quoted := bytes.TrimSuffix(out.Bytes(), []byte{'\n'})
	if bytes.ContainsAny([]byte(key), "\u2028\u2029") {
		// Go escapes these separators even with HTML escaping disabled.
		// Skip other escapes so a literal backslash-u sequence stays literal.
		escaped := quoted
		quoted = make([]byte, 0, len(escaped))
		for i := 0; i < len(escaped); i++ {
			if escaped[i] == '\\' {
				switch {
				case bytes.HasPrefix(escaped[i:], []byte(`\u2028`)):
					quoted = append(quoted, "\u2028"...)
					i += 5
					continue
				case bytes.HasPrefix(escaped[i:], []byte(`\u2029`)):
					quoted = append(quoted, "\u2029"...)
					i += 5
					continue
				}
				quoted = append(quoted, escaped[i])
				i++
			}
			quoted = append(quoted, escaped[i])
		}
	}
	return path + "[" + string(quoted) + "]"
}

type extraKey struct {
	parent string
	key    string
	value  any
}

func splitKnown(node *SettingNode, value any, path string, extras *[]extraKey) any {
	if node.Kind != "map" || node.Element != nil {
		value = yamlvalue.Resolve(value)
	}
	if node.Kind == "object" {
		if mapping, ok := value.(yamlvalue.Mapping); ok {
			out := make(map[string]any, len(mapping))
			for _, entry := range mapping {
				key, isString := entry.Key.(string)
				if child := node.child(key); isString && child != nil {
					out[key] = splitKnown(child, entry.Value, childPath(path, key), extras)
				} else if extras != nil {
					*extras = append(*extras, extraKey{path, yamlvalue.String(entry.Key), entry.Value})
				}
			}
			return out
		}
	}
	if node.Kind == "map" && node.Element != nil {
		if mapping, ok := value.(yamlvalue.Mapping); ok {
			out := make(yamlvalue.Mapping, 0, len(mapping))
			for _, entry := range mapping {
				path := mapValuePath(path, yamlvalue.String(entry.Key))
				out = append(out, yamlvalue.Entry{Key: entry.Key, Value: splitKnown(node.Element, entry.Value, path, extras)})
			}
			return out
		}
	}
	if node.Kind == "list" {
		if list, ok := value.([]any); ok {
			out := make([]any, len(list))
			for i, item := range list {
				out[i] = splitKnown(node.Element, item, indexPath(path, i), extras)
			}
			return out
		}
	}
	return value
}

// Report only the setting name. Neither the saved value nor a stale editor's
// attempted replacement should reach diagnostics or the effective config.
func inactiveWarnings(extras []extraKey, submitted map[string]any) []string {
	warnings := []string{}
	for _, setting := range []struct{ key, message string }{
		{"safe_command_patterns", "safe_command_patterns 已失效。请逐次确认非空 Bash 命令，或在可信环境中启用 YOLO。"},
		{"hooks", "hooks 已失效，不再加载或执行。请将自动化逻辑迁移到外部脚本或 SDK 客户端。"},
	} {
		if nonemptySetting(submitted[setting.key]) {
			warnings = append(warnings, setting.message)
			continue
		}
		for _, extra := range extras {
			if extra.parent == "" && extra.key == setting.key && nonemptySetting(extra.value) {
				warnings = append(warnings, setting.message)
				break
			}
		}
	}
	return warnings
}

func nonemptySetting(value any) bool {
	switch v := yamlvalue.Resolve(value).(type) {
	case nil:
		return false
	case string:
		return v != ""
	case []any:
		return len(v) > 0
	case yamlvalue.Mapping:
		return len(v) > 0
	case map[string]any:
		return len(v) > 0
	case yamlvalue.Set:
		return len(v) > 0
	case yamlvalue.PairSequence:
		return len(v.Items) > 0
	case []byte:
		return len(v) > 0
	default:
		return true
	}
}
