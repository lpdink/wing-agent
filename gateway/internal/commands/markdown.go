package commands

import (
	"encoding/json"
	"errors"
	"os"
	"regexp"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

var (
	errNotRegular = errors.New("command file is not a regular file")
	yamlBoundary  = regexp.MustCompile(`(?m)^-{3,}[\t \n]*$`)
	jsonBoundary  = regexp.MustCompile(`(?m)^[{}]$`)
)

func readMarkdown(path string) (map[string]any, string, error) {
	info, err := os.Stat(path)
	if err != nil {
		return nil, "", err
	}
	if !info.Mode().IsRegular() {
		return nil, "", errNotRegular
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, "", err
	}
	if !utf8.Valid(data) {
		return nil, "", errors.New("invalid UTF-8")
	}
	text := strings.NewReplacer("\r\n", "\n", "\r", "\n").Replace(string(data))
	text = strings.TrimSpace(text)
	for _, boundary := range []*regexp.Regexp{yamlBoundary, jsonBoundary} {
		matches := boundary.FindAllStringIndex(text, 2)
		if len(matches) != 2 || matches[0][0] != 0 {
			continue
		}
		frontmatter := text[matches[0][1]:matches[1][0]]
		body := strings.TrimSpace(text[matches[1][1]:])
		metadata, err := decodeMetadata(frontmatter, boundary == jsonBoundary)
		return metadata, body, err
	}
	return nil, text, nil
}

func decodeMetadata(frontmatter string, isJSON bool) (map[string]any, error) {
	if isJSON {
		var metadata map[string]any
		decoder := json.NewDecoder(strings.NewReader("{" + frontmatter + "}"))
		decoder.UseNumber()
		if err := decoder.Decode(&metadata); err != nil {
			return nil, err
		}
		return metadata, nil
	}
	value, err := yamlvalue.Parse([]byte(frontmatter))
	if err != nil {
		return nil, err
	}
	mapping, _ := value.(yamlvalue.Mapping)
	fields := make(map[string]any, len(mapping))
	for _, entry := range mapping {
		if key, ok := entry.Key.(string); ok {
			fields[key] = entry.Value
		}
	}
	return fields, nil
}

func truthy(value any) bool {
	switch value := value.(type) {
	case nil:
		return false
	case string:
		return value != ""
	case bool:
		return value
	case int:
		return value != 0
	case float64:
		return value != 0
	case json.Number:
		number, _ := value.Float64()
		return number != 0
	case []byte:
		return len(value) != 0
	case yamlvalue.Set:
		return len(value) != 0
	case []any:
		return len(value) != 0
	case map[string]any:
		return len(value) != 0
	case yamlvalue.Mapping:
		return len(value) != 0
	default:
		return true
	}
}
