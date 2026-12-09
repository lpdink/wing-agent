package commands

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"

	"go.yaml.in/yaml/v3"
)

var (
	yamlBoundary = regexp.MustCompile(`(?m)^-{3,}[\t \n]*$`)
	jsonBoundary = regexp.MustCompile(`(?m)^[{}]$`)
)

func readMarkdown(path string) (map[string]any, string, error) {
	info, err := os.Stat(path)
	if err != nil {
		return nil, "", err
	}
	if !info.Mode().IsRegular() {
		return nil, "", errors.New("command file is not a regular file")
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
	var metadata any
	if isJSON {
		decoder := json.NewDecoder(strings.NewReader("{" + frontmatter + "}"))
		decoder.UseNumber()
		if err := decoder.Decode(&metadata); err != nil {
			return nil, err
		}
	} else {
		reader := yaml.NewDecoder(strings.NewReader(frontmatter))
		var node yaml.Node
		if err := reader.Decode(&node); err != nil {
			if errors.Is(err, io.EOF) {
				return nil, nil
			}
			return nil, err
		}
		var next yaml.Node
		if err := reader.Decode(&next); !errors.Is(err, io.EOF) {
			return nil, errors.New("expected one YAML frontmatter document")
		}
		normalizeBools(&node)
		if err := node.Decode(&metadata); err != nil {
			return nil, err
		}
	}
	if object, ok := metadata.(map[any]any); ok {
		fields := make(map[string]any)
		for key, value := range object {
			if key, ok := key.(string); ok {
				fields[key] = value
			}
		}
		return fields, nil
	}
	fields, _ := metadata.(map[string]any)
	return fields, nil
}

func normalizeBools(node *yaml.Node) {
	if node.Kind == yaml.ScalarNode && node.Style == 0 {
		switch node.Value {
		case "yes", "Yes", "YES", "on", "On", "ON":
			node.Tag, node.Value = "!!bool", "true"
		case "no", "No", "NO", "off", "Off", "OFF":
			node.Tag, node.Value = "!!bool", "false"
		}
	}
	for _, child := range node.Content {
		normalizeBools(child)
	}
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
	case []any:
		return len(value) != 0
	case map[string]any:
		return len(value) != 0
	case map[any]any:
		return len(value) != 0
	default:
		return true
	}
}

func metadataText(value any) string {
	switch value := value.(type) {
	case nil:
		return "None"
	case bool:
		if value {
			return "True"
		}
		return "False"
	case time.Time:
		if value.Hour() == 0 && value.Minute() == 0 && value.Second() == 0 && value.Nanosecond() == 0 {
			return value.Format(time.DateOnly)
		}
		return value.Format(time.DateTime)
	default:
		return fmt.Sprint(value)
	}
}
