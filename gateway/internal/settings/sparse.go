package settings

type extraKey struct {
	parent string
	key    string
	value  any
}

func splitKnown(node *SettingNode, value any, path string, extras *[]extraKey) any {
	if node.Kind == "object" {
		if mapping, ok := value.(yamlMapping); ok {
			out := make(map[string]any, len(mapping))
			for _, entry := range mapping {
				key, isString := entry.key.(string)
				if child := node.child(key); isString && child != nil {
					out[key] = splitKnown(child, entry.value, childPath(path, key), extras)
				} else if extras != nil {
					*extras = append(*extras, extraKey{path, pythonScalar(entry.key), entry.value})
				}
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
