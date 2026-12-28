package settings

import (
	"bytes"
	"encoding/json"
	"encoding/json/jsontext"
	jsonv2 "encoding/json/v2"
	"slices"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

// DecodeEditor keeps provider options ordered while ordinary settings remain
// keyed by their schema names. Validate once before walking the token stream.
func DecodeEditor(raw json.RawMessage) (map[string]any, error) {
	object, err := wirejson.Object(raw)
	if err != nil {
		return nil, err
	}
	decoder := json.NewDecoder(bytes.NewReader(object))
	decoder.UseNumber()
	return editorValue(decoder, catalog, false).(map[string]any), nil
}

func editorValue(decoder *json.Decoder, node *SettingNode, ordered bool) any {
	token, _ := decoder.Token()
	switch token {
	case json.Delim('{'):
		if ordered || node != nil && node.Kind == "map" && node.Element == nil {
			items := yamlvalue.Mapping{}
			for decoder.More() {
				key, _ := decoder.Token()
				items = append(items, yamlvalue.Entry{Key: key, Value: editorValue(decoder, nil, true)})
			}
			_, _ = decoder.Token()
			return items
		}
		object := map[string]any{}
		for decoder.More() {
			key, _ := decoder.Token()
			name := key.(string)
			var child *SettingNode
			if node != nil {
				child = node.child(name)
			}
			object[name] = editorValue(decoder, child, false)
		}
		_, _ = decoder.Token()
		return object
	case json.Delim('['):
		var element *SettingNode
		if node != nil {
			element = node.Element
		}
		list := []any{}
		for decoder.More() {
			list = append(list, editorValue(decoder, element, ordered))
		}
		_, _ = decoder.Token()
		return list
	default:
		return token
	}
}

// Only projected mappings have string keys and no reference cycles.
type optionObject yamlvalue.Mapping

func (o optionObject) MarshalJSONTo(enc *jsontext.Encoder) error {
	if err := enc.WriteToken(jsontext.BeginObject); err != nil {
		return err
	}
	for _, entry := range o {
		if err := enc.WriteToken(jsontext.String(entry.Key.(string))); err != nil {
			return err
		}
		if err := jsonv2.MarshalEncode(enc, entry.Value); err != nil {
			return err
		}
	}
	return enc.WriteToken(jsontext.EndObject)
}

// A change to one option detaches only the edited reference. Other aliases
// may still be shared with opaque YAML outside the provider declaration.
func retainOptionAliases(next, current any) any {
	if _, ok := current.(*yamlvalue.Reference); ok && equalEditorValues(next, current) {
		return current
	}
	switch incoming := next.(type) {
	case yamlvalue.Mapping:
		old := mapItems(asMapping(current))
		out := slices.Clone(incoming)
		for i, item := range incoming {
			key, named := item.Key.(string)
			if previous, ok := old[key]; named && ok {
				out[i].Value = retainOptionAliases(item.Value, previous)
			}
		}
		return out
	case []any:
		old, _ := yamlvalue.Resolve(current).([]any)
		out := slices.Clone(incoming)
		for i := range min(len(old), len(incoming)) {
			out[i] = retainOptionAliases(incoming[i], old[i])
		}
		return out
	default:
		return next
	}
}
