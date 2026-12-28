package settings

import (
	"fmt"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

type SecretState struct {
	State string  `json:"state"`
	Hint  *string `json:"hint"`
}

func secretState(value any) SecretState {
	switch value := value.(type) {
	case missingValue:
		return SecretState{State: "absent"}
	case nil:
		return SecretState{State: "empty"}
	case string:
		if value == "" {
			return SecretState{State: "empty"}
		}
		runes := []rune(value)
		if len(runes) >= 8 {
			hint := string(runes[len(runes)-4:])
			return SecretState{State: "set", Hint: &hint}
		}
	}
	return SecretState{State: "set"}
}

func mask(node *SettingNode, value any, path string, secrets map[string]SecretState) any {
	if node.Secret {
		secrets[path] = secretState(value)
		if value == missing {
			return missing
		}
		return nil
	}
	switch value := value.(type) {
	case map[string]any:
		if node.Kind == "object" {
			out := make(map[string]any, len(value))
			for _, child := range node.Children {
				item := mask(child, getField(value, child.Key), childPath(path, child.Key), secrets)
				if item != missing {
					out[child.Key] = item
				}
			}
			return out
		}
	case []any:
		if node.Kind == "list" {
			out := make([]any, len(value))
			for index, item := range value {
				out[index] = mask(node.Element, item, indexPath(path, index), secrets)
			}
			return out
		}
	}
	if node.Kind == "map" && node.Element != nil {
		if items := asMapping(value); items != nil {
			out := make(map[string]any, len(items))
			for _, entry := range items {
				key := yamlvalue.String(entry.Key)
				out[key] = mask(node.Element, entry.Value, mapValuePath(path, key), secrets)
			}
			return out
		}
	}
	if node.Kind == "map" && node.Element == nil {
		projection := yamlProjection{ordered: true}
		return projection.value(value)
	}
	return projectValue(value)
}

const droppedSecretWarning = "无法确定 %s 属于哪一项（列表结构变化且无法按身份配对），已移除该密钥，请重新填写"
const positionalSecretWarning = "%s 按位置保留了磁盘上的值（%s）——若这是重命名，无需处理；若是替换成了新的项，请重新填写该密钥"

func resolveSecrets(node *SettingNode, value, current any, path string, warnings *[]string) any {
	if node.Secret && value == nil {
		return current
	}
	switch value := value.(type) {
	case map[string]any:
		if node.Kind == "object" {
			old, _ := current.(map[string]any)
			out := make(map[string]any, len(value))
			for _, child := range node.Children {
				item, exists := value[child.Key]
				if !exists {
					continue
				}
				resolved := resolveSecrets(child, item, getField(old, child.Key), childPath(path, child.Key), warnings)
				if resolved != missing {
					out[child.Key] = resolved
				}
			}
			return out
		}
		if node.Kind == "map" && node.Element != nil {
			old := mapItems(asMapping(current))
			out := make(map[string]any, len(value))
			for key, item := range value {
				out[key] = resolveSecrets(node.Element, item, getField(old, key), mapValuePath(path, key), warnings)
			}
			return out
		}
	case []any:
		if node.Kind == "list" {
			old, _ := current.([]any)
			return resolveSecretList(node, value, old, path, warnings)
		}
	}
	if node.Kind == "map" {
		if equalEditorValues(value, current) {
			return current
		}
		if options, ok := value.(yamlvalue.Mapping); ok {
			return retainOptionAliases(options, current)
		}
	}
	return cloneValue(value)
}

func resolveSecretList(node *SettingNode, incoming, current []any, path string, warnings *[]string) []any {
	positions := make(map[string]int)
	duplicates := make(map[string]bool)
	for index, item := range current {
		if id, _ := fieldString(item, node.identityField); node.identityField != "" && id != "" {
			_, seen := positions[id]
			duplicates[id] = duplicates[id] || seen
			positions[id] = index
		}
	}
	reserved := make(map[int]bool)
	for _, item := range incoming {
		id, _ := fieldString(item, node.identityField)
		if index, ok := positions[id]; ok && !duplicates[id] {
			reserved[index] = true
		}
	}
	out := make([]any, len(incoming))
	for index, item := range incoming {
		itemPath := indexPath(path, index)
		candidate := getIndex(current, index)
		id, _ := fieldString(item, node.identityField)
		if position, ok := positions[id]; ok && !duplicates[id] {
			out[index] = resolveSecrets(node.Element, item, current[position], itemPath, warnings)
			continue
		}
		sentinels := secretSentinels(node.Element, item, candidate, itemPath)
		if len(current) == len(incoming) && !duplicates[id] && !reserved[index] {
			for _, leaf := range sentinels {
				*warnings = append(*warnings, fmt.Sprintf(positionalSecretWarning, leaf, positionalReason(node.identityField, id)))
			}
		} else {
			for _, leaf := range sentinels {
				*warnings = append(*warnings, fmt.Sprintf(droppedSecretWarning, leaf))
			}
			candidate = missing
		}
		out[index] = resolveSecrets(node.Element, item, candidate, itemPath, warnings)
	}
	return out
}

func positionalReason(field, identity string) string {
	if field == "" {
		return "该列表没有身份字段"
	}
	if identity == "" {
		return "该项没有 " + field
	}
	return "该项的 " + field + " 与磁盘上的项不一致"
}

func secretSentinels(node *SettingNode, value, candidate any, path string) []string {
	if node.Secret && value == nil && candidate != missing && candidate != nil && candidate != "" {
		return []string{path}
	}
	var out []string
	switch value := value.(type) {
	case map[string]any:
		if node.Kind == "object" {
			old, _ := candidate.(map[string]any)
			for _, child := range node.Children {
				out = append(out, secretSentinels(child, getField(value, child.Key), getField(old, child.Key), childPath(path, child.Key))...)
			}
		}
	case []any:
		if node.Kind == "list" {
			old, _ := candidate.([]any)
			for index, item := range value {
				out = append(out, secretSentinels(node.Element, item, getIndex(old, index), indexPath(path, index))...)
			}
		}
	}
	return out
}

func equalEditorValues(left, right any) bool {
	// Only a native map from a Go caller lacks a declared member order.
	_, unordered := left.(map[string]any)
	projection := yamlProjection{ordered: !unordered}
	previous := projection.value(right)
	return !projection.pairs && equalDiskValues(projection.value(left), previous)
}
