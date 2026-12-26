package settings

import (
	"encoding/json"
	"math"
	"reflect"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

func diff(node *SettingNode, old, next any, path string, result *SaveResult) {
	switch node.Kind {
	case "object":
		oldObject, oldOK := old.(map[string]any)
		nextObject, nextOK := next.(map[string]any)
		if (oldOK || old == missing) && (nextOK || next == missing) {
			for _, child := range node.Children {
				diff(child, getField(oldObject, child.Key), getField(nextObject, child.Key), childPath(path, child.Key), result)
			}
			return
		}
	case "list":
		oldList, oldOK := old.([]any)
		nextList, nextOK := next.([]any)
		if (oldOK || old == missing) && (nextOK || next == missing) {
			for index := range max(len(oldList), len(nextList)) {
				diff(node.Element, getIndex(oldList, index), getIndex(nextList, index), indexPath(path, index), result)
			}
			return
		}
	}
	if !equalDiskValues(old, next) {
		result.Changed = append(result.Changed, path)
		if node.Apply == "restart" && node.Kind != "object" && node.Kind != "list" {
			result.RestartRequired = append(result.RestartRequired, path)
		}
	}
}

func equalDiskValues(left, right any) bool {
	left, right = diskNumber(left), diskNumber(right)
	switch left := left.(type) {
	case yamlvalue.Mapping:
		return equalMappings(left, asMapping(right))
	case map[string]any:
		return equalMappings(asMapping(left), asMapping(right))
	case []any:
		other, ok := right.([]any)
		if !ok || len(left) != len(other) {
			return false
		}
		for index, value := range left {
			if !equalDiskValues(value, other[index]) {
				return false
			}
		}
		return true
	case float64:
		other, ok := right.(float64)
		return ok && (left == other || (math.IsNaN(left) && math.IsNaN(other)))
	default:
		return reflect.DeepEqual(left, right)
	}
}

func asMapping(value any) yamlvalue.Mapping {
	switch value := value.(type) {
	case yamlvalue.Mapping:
		return value
	case map[string]any:
		mapping := make(yamlvalue.Mapping, 0, len(value))
		for key, item := range value {
			mapping = append(mapping, yamlvalue.Entry{Key: key, Value: item})
		}
		return mapping
	}
	return nil
}

func equalMappings(left, right yamlvalue.Mapping) bool {
	if right == nil || len(left) != len(right) {
		return false
	}
	for _, entry := range left {
		found := false
		for _, candidate := range right {
			if equalDiskValues(entry.Key, candidate.Key) && equalDiskValues(entry.Value, candidate.Value) {
				found = true
				break
			}
		}
		if !found {
			return false
		}
	}
	return true
}

func diskNumber(value any) any {
	switch value := value.(type) {
	case json.Number:
		if strings.ContainsAny(string(value), ".eE") {
			if number, err := value.Float64(); err == nil {
				return number
			}
		} else if number, err := strconv.Atoi(string(value)); err == nil {
			return number
		}
	case int64, uint64:
		if number, ok := asInt(value); ok {
			return number
		}
	case float32:
		return float64(value)
	}
	return value
}
