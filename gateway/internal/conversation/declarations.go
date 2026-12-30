package conversation

import (
	"encoding/json"
	"fmt"
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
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
	selected    map[toolIdentity]bool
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
	return Declarations{tools, toolIdentities(tools), true}
}

func RestoreDeclarations(published, selected []ToolDeclaration) Declarations {
	d := SyncDeclarations(published)
	d.selected = toolIdentities(selected)
	return d
}

func HasToolContext(window []Message) bool {
	return slices.ContainsFunc(window, func(m Message) bool { return m.Role == RoleUser || m.Role == RoleAssistant })
}

// PlanToolChange yields the next declaration value and an optional user
// reminder to append before publishing a hot tool change.
func (declared Declarations) PlanToolChange(window []Message, executable []ToolDeclaration, removedRefs ...string) (Declarations, *Message, error) {
	next := SyncDeclarations(executable)
	if !declared.initialized || !HasToolContext(window) {
		return next, nil, nil
	}
	previous := declared.selected
	current := next.selected
	removed, added := difference(previous, current), difference(current, previous)
	// A ref-only record can be removed before a model name is known.
	removed = append(removed, removedRefs...)
	if len(removed) == 0 && len(added) == 0 {
		return declared, nil, nil
	}
	lines := []string{ToolReminderHeader, ""}
	if len(removed) > 0 {
		lines = append(lines, "Removed: "+strings.Join(removed, ", "))
	}
	if len(added) > 0 {
		lines = append(lines, "Added: "+strings.Join(added, ", "))
	}
	lines = append(lines, "", "Available tools (full schema):", "<tools>")
	for _, tool := range next.tools {
		schema, err := wirejson.Prompt(tool.OpenAI)
		if err != nil {
			return declared, nil, fmt.Errorf("tool %q schema: %w", tool.Name, err)
		}
		lines = append(lines, schema)
	}
	lines = append(lines, "</tools>", "",
		"The tools listed in the system prompt above may be outdated.",
		"Use ONLY the tools listed in this reminder going forward.",
		"If you attempt to call a removed tool, you will receive an error.")
	declared.selected = current
	text := strings.Join(lines, "\n")
	return declared, &Message{Role: RoleUser, Content: &text, Sender: SenderSystem}, nil
}

const ToolReminderHeader = SystemReminderPrefix + " Your available tools have changed."

func IsToolReminder(m Message) bool {
	return m.Role == RoleUser && m.Sender == SenderSystem && strings.HasPrefix(m.Text(), ToolReminderHeader+"\n")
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

// A branch drops history but keeps current permissions. Carry the last full
// list forward if the cut discarded it and there is still context to correct.
func (chain *Chain) cutToolReminder(target string) *Message {
	if target == "current" {
		return nil
	}
	var kept, cut bool
	var latest *Message
	for _, node := range chain.active {
		m := node.Message
		if m == nil {
			continue
		}
		if m.UUID == target {
			cut = true
		}
		if !cut && (m.Role == RoleUser || m.Role == RoleAssistant) {
			kept = true
		}
		if kept && cut && IsToolReminder(*m) {
			latest = &Message{UUID: m.UUID, Timestamp: m.Timestamp, Role: RoleUser, Sender: SenderSystem, Content: m.Content}
		}
	}
	return latest
}

func (chain *Chain) PreserveToolReminder(plan *RewindPlan, target, id, timestamp string) error {
	if m := chain.cutToolReminder(target); m != nil {
		m.UUID, m.ParentUUID, m.Timestamp = id, plan.tip, timestamp
		plan.nodes = append(plan.nodes, Node{Message: m})
		plan.tip = id
		return chain.validate(plan.HistoryPlan)
	}
	return nil
}

// Rewind can copy the first summary with a fresh UUID but preserves its
// predecessor. A committed compact always replaces that predecessor.
func (chain *Chain) ToolWindowRoot() string {
	for _, node := range chain.active {
		m := node.Message
		if m == nil {
			continue
		}
		if m.Sender == SenderCompaction {
			if m.UnzipLastUUID != "" {
				return m.UnzipLastUUID
			}
			return m.UUID
		}
		if m.Role == RoleSystem && m.Text() == rewindMarker {
			return m.UUID
		}
		break
	}
	return ""
}
