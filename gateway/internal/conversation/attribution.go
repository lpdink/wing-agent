package conversation

import (
	"fmt"
	"strings"
	"unicode"
)

func OriginRequiresEscape(r rune) bool {
	return unicode.In(r, unicode.Cc, unicode.Cf, unicode.Zl, unicode.Zp)
}

// UserTextWithOrigin is the model request view. Stored content and origin are separate facts.
func (m Message) UserTextWithOrigin() string {
	if m.OriginSessionID == "" {
		return m.Text()
	}
	var text strings.Builder
	text.WriteString("[wing] comes from wing session: ")
	for _, r := range m.OriginSessionID {
		switch {
		case !OriginRequiresEscape(r):
			text.WriteRune(r)
		case r <= 0xff:
			fmt.Fprintf(&text, `\x%02x`, r)
		case r <= 0xffff:
			fmt.Fprintf(&text, `\u%04x`, r)
		default:
			fmt.Fprintf(&text, `\U%08x`, r)
		}
	}
	text.WriteString("\n\n")
	text.WriteString(m.Text())
	return text.String()
}
