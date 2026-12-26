package conversation

import (
	"strings"
	"unicode"
)

// SystemPrompt is the already resolved context for a model request. Append is
// restored byte-for-byte from session metadata.
type SystemPrompt struct {
	Base   string
	Append string
	Rules  string
	Skills string
}

func (prompt SystemPrompt) Compose() Message {
	parts := make([]string, 0, 4)
	for _, part := range []string{prompt.Base, prompt.Append, prompt.Rules, prompt.Skills} {
		if part != "" {
			parts = append(parts, part)
		}
	}
	text := strings.Join(parts, "\n\n")
	return Message{Role: RoleSystem, Content: &text}
}

// AppendSystemPrompt normalizes an incoming addition before it is persisted.
func AppendSystemPrompt(current, addition string) string {
	addition = trimSpace(addition)
	if addition == "" {
		return current
	}
	if current == "" {
		return addition
	}
	return current + "\n" + addition
}

func trimSpace(text string) string {
	return strings.TrimFunc(text, func(r rune) bool {
		return unicode.IsSpace(r) || (r >= '\x1c' && r <= '\x1f')
	})
}
