package settings

import (
	"encoding/json"
	"maps"
	"math"
	"reflect"
	"slices"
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
	case "map":
		if node.Element == nil {
			break
		}
		oldMap, nextMap := asMapping(old), asMapping(next)
		if (oldMap != nil || old == missing) && (nextMap != nil || next == missing) {
			oldItems, nextItems := mapItems(oldMap), mapItems(nextMap)
			keys := make([]string, 0, len(oldItems)+len(nextItems))
			for key := range oldItems {
				keys = append(keys, key)
			}
			for key := range nextItems {
				keys = append(keys, key)
			}
			slices.Sort(keys)
			for _, key := range slices.Compact(keys) {
				diff(node.Element, getField(oldItems, key), getField(nextItems, key), mapValuePath(path, key), result)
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
	return sameYAML(left, right, make(map[referencePair]bool))
}

type referencePair struct{ left, right *yamlvalue.Reference }

func sameYAML(left, right any, seen map[referencePair]bool) bool {
	leftRef, _ := left.(*yamlvalue.Reference)
	rightRef, _ := right.(*yamlvalue.Reference)
	if leftRef != nil && rightRef != nil {
		pair := referencePair{leftRef, rightRef}
		if seen[pair] {
			return true
		}
		seen[pair] = true
	}
	left, right = diskNumber(yamlvalue.Resolve(left)), diskNumber(yamlvalue.Resolve(right))
	switch left := left.(type) {
	case optionObject, yamlvalue.Mapping:
		if _, unordered := right.(map[string]any); unordered {
			return equalMappings(asMapping(left), asMapping(right), seen)
		}
		other := asMapping(right)
		return other != nil && slices.EqualFunc(asMapping(left), other, func(a, b yamlvalue.Entry) bool {
			return sameYAML(a.Key, b.Key, seen) && sameYAML(a.Value, b.Value, seen)
		})
	case map[string]any:
		if other, ok := right.(map[string]any); ok {
			return maps.EqualFunc(left, other, func(a, b any) bool { return sameYAML(a, b, seen) })
		}
		return equalMappings(asMapping(left), asMapping(right), seen)
	case yamlvalue.Set:
		other, ok := right.(yamlvalue.Set)
		return ok && len(left) == len(other) && reflect.DeepEqual(left, other)
	case yamlvalue.PairSequence:
		other, ok := right.(yamlvalue.PairSequence)
		return ok && left.Tag == other.Tag && sameYAML(left.Items, other.Items, seen)
	case []any:
		other, ok := right.([]any)
		if !ok || len(left) != len(other) {
			return false
		}
		for index, value := range left {
			if !sameYAML(value, other[index], seen) {
				return false
			}
		}
		return true
	case float64:
		other, ok := right.(float64)
		return ok && (math.Float64bits(left) == math.Float64bits(other) || (math.IsNaN(left) && math.IsNaN(other)))
	default:
		return reflect.DeepEqual(left, right)
	}
}

func asMapping(value any) yamlvalue.Mapping {
	switch value := yamlvalue.Resolve(value).(type) {
	case optionObject:
		return yamlvalue.Mapping(value)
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

func mapItems(mapping yamlvalue.Mapping) map[string]any {
	out := make(map[string]any, len(mapping))
	for _, entry := range mapping {
		if key, ok := entry.Key.(string); ok {
			out[key] = entry.Value
		}
	}
	return out
}

func equalMappings(left, right yamlvalue.Mapping, seen map[referencePair]bool) bool {
	if right == nil || len(left) != len(right) {
		return false
	}
	for _, entry := range left {
		found := false
		for _, candidate := range right {
			if sameYAML(entry.Key, candidate.Key, seen) {
				found = sameYAML(entry.Value, candidate.Value, seen)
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
			if decimal, ok := splitDecimal(value); ok {
				return decimal
			}
			return json.Number(scalarText(value))
		} else if number, err := strconv.Atoi(string(value)); err == nil {
			return number
		}
	case int64, uint64:
		if number, ok := asInt(value); ok {
			return number
		}
	case float32:
		return diskNumber(float64(value))
	case float64:
		if !math.IsNaN(value) && !math.IsInf(value, 0) {
			return diskNumber(json.Number(yamlvalue.String(value)))
		}
	}
	return value
}
