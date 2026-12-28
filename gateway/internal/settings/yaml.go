package settings

import (
	"encoding/json"
	"math"
	"reflect"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

type yamlProjection struct {
	runtime bool
	ordered bool
	active  map[*yamlvalue.Reference]bool
	cyclic  bool
	pairs   bool
}

func projectValue(value any) any {
	p := yamlProjection{}
	return p.value(value)
}

func projectRuntime(value any) (any, bool) {
	p := yamlProjection{runtime: true, ordered: true}
	projected := p.value(value)
	return projected, p.cyclic
}

func (p *yamlProjection) value(value any) any {
	switch value := value.(type) {
	case *yamlvalue.Reference:
		if p.active[value] {
			p.cyclic = true
			return nil
		}
		if p.active == nil {
			p.active = make(map[*yamlvalue.Reference]bool)
		}
		p.active[value] = true
		defer delete(p.active, value)
		return p.value(value.Target)
	case yamlvalue.PairSequence:
		p.pairs = true
		return p.value(value.Items)
	case optionObject:
		return p.value(yamlvalue.Mapping(value))
	case yamlvalue.Mapping:
		out := make(map[string]any, len(value))
		var keys []string
		for _, entry := range value {
			key := yamlvalue.String(entry.Key)
			switch typed := entry.Key.(type) {
			case bool:
				key = strconv.FormatBool(typed)
			case nil:
				if p.runtime {
					key = "null"
				}
			case yamlvalue.Timestamp:
				key = typed.ISO
			}
			if _, seen := out[key]; p.ordered && !seen {
				keys = append(keys, key)
			}
			out[key] = p.value(entry.Value)
		}
		if p.ordered {
			object := make(optionObject, 0, len(keys))
			for _, key := range keys {
				object = append(object, yamlvalue.Entry{Key: key, Value: out[key]})
			}
			return object
		}
		return out
	case map[string]any:
		out := make(map[string]any, len(value))
		for key, item := range value {
			out[key] = p.value(item)
		}
		return out
	case []any:
		out := make([]any, len(value))
		for i, item := range value {
			out[i] = p.value(item)
		}
		return out
	case yamlvalue.Set:
		return p.value([]any(value))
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
	case json.Number:
		return json.Number(scalarText(value))
	case float32:
		return p.value(float64(value))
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
	switch value := value.(type) {
	case yamlvalue.Set:
		return "set"
	case []any:
		return "list"
	case []byte:
		return "bytes"
	case yamlvalue.Timestamp:
		return "date"
	case json.Number:
		if strings.ContainsAny(value.String(), ".eE") {
			return "float"
		}
		return "int"
	case string:
		return "str"
	case float64:
		return "float"
	default:
		return reflect.TypeOf(value).Name()
	}
}

// Decimal equality ignores spelling changes by JSON editors, but preserves
// negative zero and the distinction between integer and floating YAML tags.
type decimalValue struct {
	digits string
	power  int
}

func splitDecimal(value json.Number) (decimalValue, bool) {
	mantissa, exponent, scientific := strings.Cut(strings.ToLower(value.String()), "e")
	unsigned, negative := strings.CutPrefix(mantissa, "-")
	whole, fraction, _ := strings.Cut(unsigned, ".")
	digits := strings.TrimLeft(whole+fraction, "0")
	if digits == "" {
		if negative {
			return decimalValue{digits: "-0"}, true
		}
		return decimalValue{digits: "0"}, true
	}
	var power int64
	if scientific {
		var err error
		power, err = strconv.ParseInt(exponent, 10, 32)
		if err != nil {
			return decimalValue{}, false
		}
	}
	trimmed := strings.TrimRight(digits, "0")
	scale := int(power) - len(fraction) + len(digits) - len(trimmed)
	if negative {
		trimmed = "-" + trimmed
	}
	return decimalValue{trimmed, scale}, true
}
