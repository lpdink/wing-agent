package conversation

import (
	"encoding/json"
	"fmt"
	"slices"
	"strings"
)

// ToolDeclaration identifies the executable tool and its ordered OpenAI
// schema, supplied by the tool registry. Payload is read-only.
type ToolDeclaration struct {
	Namespace string
	Name      string
	OpenAI    json.RawMessage
}

// Declarations is a session-owned value. A zero value initializes from the
// first executable set, including when resumed history is already populated.
type Declarations struct {
	tools       []ToolDeclaration
	initialized bool
}

func (declared Declarations) Tools() []ToolDeclaration {
	return slices.Clone(declared.tools)
}

// SyncDeclarations freezes a new snapshot for cold initialization or after a
// confirmed compression commit.
func SyncDeclarations(executable []ToolDeclaration) Declarations {
	tools := slices.Clone(executable)
	slices.SortStableFunc(tools, func(a, b ToolDeclaration) int { return strings.Compare(a.Name, b.Name) })
	return Declarations{tools, true}
}

// PlanToolChange yields the next declaration value and an optional user
// reminder to append before publishing a hot tool change.
func (declared Declarations) PlanToolChange(window []Message, executable []ToolDeclaration) (Declarations, *Message, error) {
	next := SyncDeclarations(executable)
	if !declared.initialized || !slices.ContainsFunc(window, func(message Message) bool {
		return message.Role == RoleUser || message.Role == RoleAssistant
	}) {
		return next, nil, nil
	}
	previous := toolIdentities(declared.tools)
	current := toolIdentities(executable)
	removed, added := difference(previous, current), difference(current, previous)
	if len(removed) == 0 && len(added) == 0 {
		return declared, nil, nil
	}
	lines := []string{SystemReminderPrefix + " Your available tools have changed.", ""}
	if len(removed) > 0 {
		lines = append(lines, "Removed: "+strings.Join(removed, ", "))
	}
	if len(added) > 0 {
		lines = append(lines, "Added: "+strings.Join(added, ", "))
	}
	lines = append(lines, "", "Available tools (full schema):", "<tools>")
	for _, tool := range next.tools {
		if !objectOrMissing(tool.OpenAI) || len(tool.OpenAI) == 0 {
			return declared, nil, fmt.Errorf("tool %q is missing its OpenAI schema object", tool.Name)
		}
		schema, err := spacedJSON(tool.OpenAI)
		if err != nil {
			return declared, nil, fmt.Errorf("tool %q schema: %w", tool.Name, err)
		}
		lines = append(lines, schema)
	}
	lines = append(lines, "</tools>", "",
		"The tools listed in the system prompt above may be outdated.",
		"Use ONLY the tools listed in this reminder going forward.",
		"If you attempt to call a removed tool, you will receive an error.")
	text := strings.Join(lines, "\n")
	return declared, &Message{Role: RoleUser, Content: &text, Sender: SenderSystem}, nil
}

type toolIdentity struct{ namespace, name string }

func toolIdentities(tools []ToolDeclaration) map[toolIdentity]bool {
	result := make(map[toolIdentity]bool, len(tools))
	for _, tool := range tools {
		result[toolIdentity{tool.Namespace, tool.Name}] = true
	}
	return result
}

func difference(left, right map[toolIdentity]bool) []string {
	var entries []toolIdentity
	for tool := range left {
		if !right[tool] {
			entries = append(entries, tool)
		}
	}
	slices.SortFunc(entries, func(a, b toolIdentity) int {
		if cmp := strings.Compare(a.namespace, b.namespace); cmp != 0 {
			return cmp
		}
		return strings.Compare(a.name, b.name)
	})
	out := make([]string, 0, len(entries))
	for _, tool := range entries {
		out = append(out, fmt.Sprintf("%s (namespace: %s)", tool.name, tool.namespace))
	}
	return out
}
