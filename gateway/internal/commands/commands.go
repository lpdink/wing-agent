// Package commands loads user Markdown commands and renders their prompt text.
package commands

import (
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"unicode"

	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
	"github.com/lpdink/wing-agent/gateway/internal/settings/yamlvalue"
)

type Command struct {
	Name        string   `json:"name"`
	Aliases     []string `json:"aliases"`
	Description string   `json:"description"`
	Params      string   `json:"params"`
	file        string
}

type Diagnostic struct {
	Path    string
	Message string
}

// Registry is an immutable registration snapshot.
type Registry struct {
	byName map[string]Command
	order  []Command
}

// Load reads command metadata from each path pattern in declaration order.
// Per-file errors produce diagnostics. A pattern error returns an empty registry.
func Load(cwd string, patterns []string) (*Registry, []Diagnostic, error) {
	var definitions []Command
	var diagnostics []Diagnostic
	for _, pattern := range patterns {
		paths, err := resourcepath.Match(cwd, pattern, true)
		if err != nil {
			return &Registry{}, diagnostics, err
		}
		slices.Sort(paths)
		for _, path := range paths {
			command, diagnostic := loadCommand(path)
			if diagnostic != "" {
				diagnostics = append(diagnostics, Diagnostic{Path: path, Message: diagnostic})
			}
			if command != nil {
				definitions = append(definitions, *command)
			}
		}
	}
	return newRegistry(definitions), diagnostics, nil
}

func newRegistry(definitions []Command) *Registry {
	primary := make(map[string]int, len(definitions))
	for index, command := range definitions {
		primary[command.Name] = index
	}
	aliases := make(map[string]int)
	for index, command := range definitions {
		if primary[command.Name] != index {
			continue
		}
		for _, alias := range command.Aliases {
			if _, exists := primary[alias]; !exists {
				aliases[alias] = index
			}
		}
	}
	registry := &Registry{byName: make(map[string]Command, len(primary)+len(aliases))}
	for index, command := range definitions {
		if primary[command.Name] != index {
			continue
		}
		declared := command.Aliases
		command.Aliases = []string{}
		for _, alias := range declared {
			if owner, exists := aliases[alias]; exists && owner == index {
				command.Aliases = append(command.Aliases, alias)
				delete(aliases, alias)
			}
		}
		registry.order = append(registry.order, command)
		registry.byName[command.Name] = command
		for _, alias := range command.Aliases {
			registry.byName[alias] = command
		}
	}
	return registry
}

func (r *Registry) List() []Command {
	commands := []Command{}
	if r == nil {
		return commands
	}
	for _, command := range r.order {
		command.Aliases = slices.Clone(command.Aliases)
		commands = append(commands, command)
	}
	return commands
}

// Expand reads the command's current file contents when the name is registered.
func (r *Registry) Expand(name, args string) (text string, found bool, err error) {
	if r == nil {
		return "", false, nil
	}
	command, found := r.byName[name]
	if !found {
		return "", false, nil
	}
	_, text, err = readMarkdown(command.file)
	if err != nil {
		return "", false, fmt.Errorf("read prompt command file %s: %w", command.file, err)
	}
	text = strings.ReplaceAll(text, "$ARGUMENTS", args)
	if strings.HasPrefix(strings.TrimSpace(text), "/") {
		text = " " + text
	}
	if args != "" {
		text += " <user_input>" + args + "</user_input>"
	}
	return text, true, nil
}

// ExpandInput resolves a slash command. Unknown commands and unreadable files
// return the original input, so callers can record a diagnostic and still deliver it.
func (r *Registry) ExpandInput(input string) (string, error) {
	if !strings.HasPrefix(input, "/") {
		return input, nil
	}
	inputBody := strings.TrimLeftFunc(strings.TrimLeft(input, "/"), unicode.IsSpace)
	name, args := inputBody, ""
	if index := strings.IndexFunc(inputBody, unicode.IsSpace); index >= 0 {
		name = inputBody[:index]
		args = strings.TrimLeftFunc(inputBody[index:], unicode.IsSpace)
	}
	if name == "" {
		return input, nil
	}
	text, found, err := r.Expand(name, args)
	if !found {
		return input, err
	}
	return text, nil
}

func loadCommand(path string) (*Command, string) {
	metadata, _, err := readMarkdown(path)
	if errors.Is(err, errNotRegular) {
		return nil, ""
	}
	if err != nil {
		return nil, fmt.Sprintf("Failed to load prompt command: %v", err)
	}
	name := commandName(metadata["name"])
	if name == "" {
		return nil, "missing required 'name' field"
	}
	command := Command{
		Name:    name,
		Aliases: []string{}, Params: "[args]", file: path,
	}
	if description, exists := metadata["description"]; exists {
		command.Description = yamlvalue.String(description)
	}
	raw, exists := metadata["aliases"]
	if !exists {
		return &command, ""
	}
	aliases, ok := raw.([]any)
	if !ok {
		return &command, "'aliases' should be a list"
	}
	for _, alias := range aliases {
		command.Aliases = append(command.Aliases, yamlvalue.String(alias))
	}
	return &command, ""
}

// Keep scalar names and the YAML off/false convention for disabled commands.
func commandName(raw any) string {
	switch value := raw.(type) {
	case string, yamlvalue.Timestamp:
	case bool:
		if !value {
			return ""
		}
	case int:
		if value == 0 {
			return ""
		}
	case float64:
		if value == 0 {
			return ""
		}
	case json.Number:
		mantissa, _, _ := strings.Cut(strings.ToLower(value.String()), "e")
		if !strings.ContainsAny(mantissa, "123456789") {
			return ""
		}
	default:
		return ""
	}
	return strings.ReplaceAll(yamlvalue.String(raw), " ", "")
}
