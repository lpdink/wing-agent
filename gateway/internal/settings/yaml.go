package settings

import (
	"encoding/json"
	"math"
	"reflect"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

func projectValue(value any) any { return projectYAML(value, false) }

func projectRuntime(value any) any { return projectYAML(value, true) }

func projectYAML(value any, runtime bool) any {
	switch value := value.(type) {
	case yamlvalue.Mapping:
		out := make(map[string]any, len(value))
		for _, entry := range value {
			key := yamlvalue.String(entry.Key)
			switch typed := entry.Key.(type) {
			case bool:
				key = strconv.FormatBool(typed)
			case nil:
				if runtime {
					key = "null"
				}
			case yamlvalue.Timestamp:
				key = typed.ISO
			}
			out[key] = projectYAML(entry.Value, runtime)
		}
		return out
	case map[string]any:
		out := make(map[string]any, len(value))
		for key, item := range value {
			out[key] = projectYAML(item, runtime)
		}
		return out
	case []any:
		out := make([]any, len(value))
		for i, item := range value {
			out[i] = projectYAML(item, runtime)
		}
		return out
	case yamlvalue.Set:
		return projectYAML([]any(value), runtime)
	case yamlvalue.Timestamp:
		return value.ISO
	case []byte:
		return strings.ToValidUTF8(string(value), "\uFFFD")
	case int:
		return json.Number(strconv.Itoa(value))
	case int64:
		return json.Number(strconv.FormatInt(value, 10))
	case uint64:
		return json.Number(strconv.FormatUint(value, 10))
	case float32:
		return projectYAML(float64(value), runtime)
	case json.Number:
		if strings.ContainsAny(string(value), ".eE") {
			if number, err := value.Float64(); err == nil {
				return projectYAML(number, runtime)
			}
		}
		return value
	case float64:
		if math.IsNaN(value) || math.IsInf(value, 0) {
			return nil
		}
		return json.Number(yamlvalue.String(value))
	default:
		return value
	}
}

func yamlType(value any) string {
	switch value.(type) {
	case yamlvalue.Set:
		return "set"
	case []any:
		return "list"
	case []byte:
		return "bytes"
	case yamlvalue.Timestamp:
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
