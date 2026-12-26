package provider

import (
	"encoding/json"
	"strconv"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const toolUnicodeError = "Tool call arguments must be valid UTF-8. Replace lone surrogate characters."

// argumentText retains invalid Unicode that encoding/json replaces while
// decoding the outer JSON string around a tool argument fragment.
type argumentText struct {
	text        string
	invalidUTF8 bool
}

func (a *argumentText) UnmarshalJSON(raw []byte) error {
	*a = argumentText{invalidUTF8: !validToolUnicode(raw)}
	return json.Unmarshal(raw, &a.text)
}

func (c *pendingCall) appendArgs(fragment argumentText) {
	c.args.WriteString(fragment.text)
	c.invalidUTF8 = c.invalidUTF8 || fragment.invalidUTF8
}

func (c *pendingCall) finalize() conversation.Block {
	return finalizedToolText(c.id, c.name, argumentText{c.args.String(), c.invalidUTF8})
}

func finalizedToolText(id, name string, raw argumentText) conversation.Block {
	block := finalizedTool(id, name, raw.text)
	if block.InputError == nil && raw.invalidUTF8 {
		block.Input = json.RawMessage(`{}`)
		message := toolUnicodeError
		block.InputError = &message
	}
	return block
}

// The caller has already validated the JSON syntax.
func validToolUnicode(raw []byte) bool {
	if !utf8.Valid(raw) {
		return false
	}
	for i := 0; i+1 < len(raw); i++ {
		if raw[i] != '\\' {
			continue
		}
		i++
		if raw[i] != 'u' {
			continue
		}
		code, _ := strconv.ParseUint(string(raw[i+1:i+5]), 16, 16)
		i += 4
		switch {
		case code >= 0xdc00 && code <= 0xdfff:
			return false
		case code >= 0xd800 && code <= 0xdbff:
			if i+6 >= len(raw) || raw[i+1] != '\\' || raw[i+2] != 'u' {
				return false
			}
			low, _ := strconv.ParseUint(string(raw[i+3:i+7]), 16, 16)
			if low < 0xdc00 || low > 0xdfff {
				return false
			}
			i += 6
		}
	}
	return true
}
